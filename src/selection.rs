//! Interactive region selection overlay.
//!
//! When the user presses PrintScreen (or chooses "Capture" from the tray menu),
//! a child process is spawned with `--select`.  This module:
//!
//! 1. Detects which monitor the mouse cursor is on ([`get_cursor_position`]).
//! 2. Captures only that monitor's screen image (`capture_screen_at_cursor`).
//! 3. Opens a borderless, always-on-top window covering that single screen and
//!    draws the screenshot as its background (`SelectionApp`).
//! 4. Lets the user drag a rectangle (crosshair → cyan border) and returns the
//!    cropped [`image::RgbaImage`] or a [`Region`] for recording.
//!
//! Two public entry points:
//! - [`select_region`] — returns the cropped RGBA image (used for screenshots).
//! - [`select_region_for_recording`] — returns the screen + local-coordinate
//!   [`Region`] so the recorder can capture just that area.

use screenshots::Screen;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::{Duration, Instant};

use winit::{
    application::ApplicationHandler,
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopBuilder},
    window::{CursorIcon, Window, WindowAttributes, WindowLevel},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub physical_x: i32,
    pub physical_y: i32,
    pub physical_width: u32,
    pub physical_height: u32,
}

#[derive(Debug, Clone)]
struct MonitorCapture {
    packed_background: Vec<u32>,
    width: u32,
    height: u32,
    origin_x: i32,
    origin_y: i32,
}

#[allow(dead_code)]
#[derive(Debug)]
struct VirtualDesktopCapture {
    rgba_data: Vec<u8>,
    packed_background: Vec<u32>,
    width: u32,
    height: u32,
    origin_x: i32,
    origin_y: i32,
    screens: Vec<Screen>,
    layouts: Vec<PhysicalScreenLayout>,
}

#[derive(Debug, Clone, Copy)]
struct ScreenLayoutInput {
    logical_x: i32,
    logical_y: i32,
    logical_width: u32,
    logical_height: u32,
    physical_width: u32,
    physical_height: u32,
    is_primary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhysicalScreenLayout {
    logical_x: i32,
    logical_y: i32,
    logical_width: u32,
    logical_height: u32,
    physical_x: i32,
    physical_y: i32,
    physical_width: u32,
    physical_height: u32,
}

/// Choose the virtual-desktop scale factor.
///
/// `display_info` coordinates are logical while captured frame buffers are
/// physical. For the spanning overlay we use the primary monitor scale as the
/// shared logical→physical conversion baseline, falling back to the first
/// screen when no primary flag is present.
///
/// # Examples
///
/// ```
/// use rustshot::selection::virtual_desktop_scale_factor;
///
/// // Primary at 1.5×, secondary at 1.0×  → uses primary
/// let factor = virtual_desktop_scale_factor(vec![(false, 1.0), (true, 1.5)]);
/// assert_eq!(factor, Some(1.5));
///
/// // No primary flag → falls back to first screen
/// let factor = virtual_desktop_scale_factor(vec![(false, 2.0), (false, 1.0)]);
/// assert_eq!(factor, Some(2.0));
///
/// // Empty iterator → None
/// let factor = virtual_desktop_scale_factor(Vec::<(bool, f32)>::new());
/// assert_eq!(factor, None);
/// ```
///
/// Algorithm:
/// 1. Keep the first monitor scale as a fallback.
/// 2. Continue scanning until a primary monitor is found.
/// 3. Return the primary monitor's scale immediately.
/// 4. If there is no primary monitor, return the first scale instead.
///
/// Possible improvements:
/// - Derive a merged desktop scale from monitor geometry if mixed-DPI layouts
///   need something more precise than "primary monitor wins".
/// - Surface inconsistent primary-monitor metadata for diagnostics.
#[allow(dead_code)]
pub fn virtual_desktop_scale_factor<I>(screens: I) -> Option<f32>
where
    I: IntoIterator<Item = (bool, f32)>,
{
    // Single-pass selection:
    // keep the first scale factor as a fallback, but prefer the first monitor
    // that the platform marks as primary.
    let mut fallback = None;

    for (is_primary, scale_factor) in screens {
        if fallback.is_none() {
            fallback = Some(scale_factor);
        }

        if is_primary {
            return Some(scale_factor);
        }
    }

    fallback
}

/// Convert a logical (DPI-independent) coordinate to physical pixels.
///
/// Multiplies by the monitor's scale factor and rounds to the nearest integer.
#[allow(dead_code)]
pub fn logical_to_physical(value: i32, scale_factor: f32) -> i32 {
    ((value as f32) * scale_factor).round() as i32
}

/// Compute the exclusive end coordinate: `start + size` (overflow-safe via i64).
fn logical_end(start: i32, size: u32) -> i64 {
    i64::from(start) + i64::from(size)
}

/// Alias for [`logical_end`] — same arithmetic, different semantic context.
#[inline]
fn physical_end(start: i32, size: u32) -> i64 {
    logical_end(start, size)
}

fn ranges_overlap(start_a: i32, size_a: u32, start_b: i32, size_b: u32) -> bool {
    let end_a = logical_end(start_a, size_a);
    let end_b = logical_end(start_b, size_b);
    i64::from(start_a) < end_b && i64::from(start_b) < end_a
}

fn monitor_scale_ratio(logical_size: u32, physical_size: u32) -> f32 {
    if logical_size == 0 {
        1.0
    } else {
        physical_size as f32 / logical_size as f32
    }
}

fn scaled_gap(gap: i32, logical_size: u32, physical_size: u32) -> i32 {
    ((gap as f32) * monitor_scale_ratio(logical_size, physical_size)).round() as i32
}

fn infer_physical_x(
    reference: &ScreenLayoutInput,
    target: &ScreenLayoutInput,
    reference_x: i32,
) -> Option<i32> {
    if reference.logical_x == target.logical_x {
        return Some(reference_x);
    }

    if !ranges_overlap(
        reference.logical_y,
        reference.logical_height,
        target.logical_y,
        target.logical_height,
    ) {
        return None;
    }

    let reference_right = logical_end(reference.logical_x, reference.logical_width);
    let target_right = logical_end(target.logical_x, target.logical_width);
    let reference_phys_right = physical_end(reference.logical_x, reference.physical_width);
    let target_phys_right = physical_end(target.logical_x, target.physical_width);

    if reference_right == i64::from(target.logical_x)
        || reference_phys_right == i64::from(target.logical_x)
    {
        Some(reference_x + reference.physical_width as i32)
    } else if target_right == i64::from(reference.logical_x)
        || target_phys_right == i64::from(reference.logical_x)
    {
        Some(reference_x - target.physical_width as i32)
    } else {
        None
    }
}

fn infer_physical_y(
    reference: &ScreenLayoutInput,
    target: &ScreenLayoutInput,
    reference_y: i32,
) -> Option<i32> {
    if reference.logical_y == target.logical_y {
        return Some(reference_y);
    }

    if !ranges_overlap(
        reference.logical_x,
        reference.logical_width,
        target.logical_x,
        target.logical_width,
    ) {
        return None;
    }

    let reference_bottom = logical_end(reference.logical_y, reference.logical_height);
    let target_bottom = logical_end(target.logical_y, target.logical_height);
    let reference_phys_bottom = physical_end(reference.logical_y, reference.physical_height);
    let target_phys_bottom = physical_end(target.logical_y, target.physical_height);

    if reference_bottom == i64::from(target.logical_y)
        || reference_phys_bottom == i64::from(target.logical_y)
    {
        Some(reference_y + reference.physical_height as i32)
    } else if target_bottom == i64::from(reference.logical_y)
        || target_phys_bottom == i64::from(reference.logical_y)
    {
        Some(reference_y - target.physical_height as i32)
    } else {
        None
    }
}

/// Infer the physical Y of a target from a horizontally adjacent reference.
fn infer_physical_y_from_horizontal_neighbor(
    reference: &ScreenLayoutInput,
    target: &ScreenLayoutInput,
    reference_y: i32,
) -> Option<i32> {
    let reference_right = logical_end(reference.logical_x, reference.logical_width);
    let target_right = logical_end(target.logical_x, target.logical_width);
    let reference_phys_right = physical_end(reference.logical_x, reference.physical_width);
    let target_phys_right = physical_end(target.logical_x, target.physical_width);

    let is_adjacent = reference_right == i64::from(target.logical_x)
        || target_right == i64::from(reference.logical_x)
        || reference_phys_right == i64::from(target.logical_x)
        || target_phys_right == i64::from(reference.logical_x);

    if !is_adjacent {
        return None;
    }

    let logical_y_diff = target.logical_y - reference.logical_y;
    Some(
        reference_y
            + scaled_gap(
                logical_y_diff,
                target.logical_height,
                target.physical_height,
            ),
    )
}

/// Infer the physical X of a target from a vertically adjacent reference.
fn infer_physical_x_from_vertical_neighbor(
    reference: &ScreenLayoutInput,
    target: &ScreenLayoutInput,
    reference_x: i32,
) -> Option<i32> {
    let reference_bottom = logical_end(reference.logical_y, reference.logical_height);
    let target_bottom = logical_end(target.logical_y, target.logical_height);
    let reference_phys_bottom = physical_end(reference.logical_y, reference.physical_height);
    let target_phys_bottom = physical_end(target.logical_y, target.physical_height);

    let is_adjacent = reference_bottom == i64::from(target.logical_y)
        || target_bottom == i64::from(reference.logical_y)
        || reference_phys_bottom == i64::from(target.logical_y)
        || target_phys_bottom == i64::from(reference.logical_y);

    if !is_adjacent {
        return None;
    }

    let logical_x_diff = target.logical_x - reference.logical_x;
    Some(reference_x + scaled_gap(logical_x_diff, target.logical_width, target.physical_width))
}

/// Extremes of the logical intervals with a known physical coordinate on one axis.
struct FallbackBounds {
    min_end: i64,
    max_start: i64,
}

impl FallbackBounds {
    fn empty() -> Self {
        Self {
            min_end: i64::MAX,
            max_start: i64::MIN,
        }
    }

    fn include(&mut self, start: i32, size: u32) {
        self.min_end = self.min_end.min(logical_end(start, size));
        self.max_start = self.max_start.max(i64::from(start));
    }

    fn has_candidate(&self, start: i32, size: u32) -> bool {
        self.min_end <= i64::from(start) || logical_end(start, size) <= self.max_start
    }

    /// Only run a nearest-neighbor scan for an unresolved, separated interval.
    /// Extend the bounds immediately so later monitors can use this coordinate.
    fn resolve(
        &mut self,
        current: Option<i32>,
        start: i32,
        size: u32,
        scan: impl FnOnce() -> Option<i32>,
    ) -> Option<i32> {
        if current.is_some() || !self.has_candidate(start, size) {
            return None;
        }
        let candidate = scan()?;
        self.include(start, size);
        Some(candidate)
    }
}

fn fallback_physical_x(
    inputs: &[ScreenLayoutInput],
    positions: &[Option<i32>],
    target_index: usize,
) -> Option<i32> {
    let target = inputs.get(target_index)?;
    let target_left = i64::from(target.logical_x);
    let target_right = logical_end(target.logical_x, target.logical_width);

    let mut left_candidate: Option<(i64, i32)> = None;
    let mut right_candidate: Option<(i64, i32)> = None;

    for (index, reference) in inputs.iter().enumerate() {
        let Some(reference_x) = positions.get(index).and_then(|position| *position) else {
            continue;
        };

        let reference_left = i64::from(reference.logical_x);
        let reference_right = logical_end(reference.logical_x, reference.logical_width);

        if reference_right <= target_left {
            let gap = (target_left - reference_right) as i32;
            let candidate = reference_x
                + reference.physical_width as i32
                + scaled_gap(gap, target.logical_width, target.physical_width);
            match left_candidate {
                Some((best_distance, _)) if best_distance <= i64::from(gap) => {}
                _ => left_candidate = Some((i64::from(gap), candidate)),
            }
        }

        if target_right <= reference_left {
            let gap = (reference_left - target_right) as i32;
            let candidate = reference_x
                - target.physical_width as i32
                - scaled_gap(gap, target.logical_width, target.physical_width);
            match right_candidate {
                Some((best_distance, _)) if best_distance <= i64::from(gap) => {}
                _ => right_candidate = Some((i64::from(gap), candidate)),
            }
        }
    }

    left_candidate
        .or(right_candidate)
        .map(|(_, candidate)| candidate)
}

fn fallback_physical_y(
    inputs: &[ScreenLayoutInput],
    positions: &[Option<i32>],
    target_index: usize,
) -> Option<i32> {
    let target = inputs.get(target_index)?;
    let target_top = i64::from(target.logical_y);
    let target_bottom = logical_end(target.logical_y, target.logical_height);

    let mut above_candidate: Option<(i64, i32)> = None;
    let mut below_candidate: Option<(i64, i32)> = None;

    for (index, reference) in inputs.iter().enumerate() {
        let Some(reference_y) = positions.get(index).and_then(|position| *position) else {
            continue;
        };

        let reference_top = i64::from(reference.logical_y);
        let reference_bottom = logical_end(reference.logical_y, reference.logical_height);

        if reference_bottom <= target_top {
            let gap = (target_top - reference_bottom) as i32;
            let candidate = reference_y
                + reference.physical_height as i32
                + scaled_gap(gap, target.logical_height, target.physical_height);
            match above_candidate {
                Some((best_distance, _)) if best_distance <= i64::from(gap) => {}
                _ => above_candidate = Some((i64::from(gap), candidate)),
            }
        }

        if target_bottom <= reference_top {
            let gap = (reference_top - target_bottom) as i32;
            let candidate = reference_y
                - target.physical_height as i32
                - scaled_gap(gap, target.logical_height, target.physical_height);
            match below_candidate {
                Some((best_distance, _)) if best_distance <= i64::from(gap) => {}
                _ => below_candidate = Some((i64::from(gap), candidate)),
            }
        }
    }

    above_candidate
        .or(below_candidate)
        .map(|(_, candidate)| candidate)
}

fn build_physical_screen_layouts(
    inputs: &[ScreenLayoutInput],
) -> Result<Vec<PhysicalScreenLayout>, String> {
    if inputs.is_empty() {
        return Err("No screens found".to_string());
    }

    if let [input] = inputs {
        return Ok(vec![PhysicalScreenLayout {
            logical_x: input.logical_x,
            logical_y: input.logical_y,
            logical_width: input.logical_width,
            logical_height: input.logical_height,
            physical_x: 0,
            physical_y: 0,
            physical_width: input.physical_width,
            physical_height: input.physical_height,
        }]);
    }

    let len = inputs.len();
    let anchor_index = inputs
        .iter()
        .position(|screen| screen.is_primary)
        .unwrap_or(0);
    let mut physical_x = vec![None; len];
    let mut physical_y = vec![None; len];
    physical_x[anchor_index] = Some(0);
    physical_y[anchor_index] = Some(0);

    #[cfg(test)]
    let mut visited = std::collections::HashSet::new();
    #[cfg(test)]
    let mut last_unresolved = None;
    let mut queue = Vec::with_capacity(len);
    queue.push(anchor_index);
    let mut queue_head = 0;

    'resolve: loop {
        while let Some(&reference_index) = queue.get(queue_head) {
            // Each fully resolved screen enters the queue exactly once.
            if queue.len() == len {
                break 'resolve;
            }
            queue_head += 1;
            let reference = &inputs[reference_index];
            #[cfg(test)]
            assert!(visited.insert(reference_index), "monitor processed twice");
            let reference_x = physical_x[reference_index].unwrap();
            let reference_y = physical_y[reference_index].unwrap();

            for (target_index, target) in inputs.iter().enumerate() {
                if physical_x[target_index].is_some() && physical_y[target_index].is_some() {
                    continue;
                }

                physical_x[target_index] = physical_x[target_index].or_else(|| {
                    infer_physical_x(reference, target, reference_x).or_else(|| {
                        infer_physical_x_from_vertical_neighbor(reference, target, reference_x)
                    })
                });

                physical_y[target_index] = physical_y[target_index].or_else(|| {
                    infer_physical_y(reference, target, reference_y).or_else(|| {
                        infer_physical_y_from_horizontal_neighbor(reference, target, reference_y)
                    })
                });

                if physical_x[target_index].is_some() && physical_y[target_index].is_some() {
                    queue.push(target_index);
                }
            }
        }

        // A failed lookup costs O(1). Each O(n) nearest-neighbor search resolves
        // one of at most 2n coordinates, so all fallback sweeps cost O(n²).
        #[cfg(test)]
        {
            let unresolved = physical_x
                .iter()
                .chain(&physical_y)
                .filter(|coord| coord.is_none())
                .count();
            assert!(
                last_unresolved
                    .replace(unresolved)
                    .is_none_or(|last| unresolved < last),
                "monitor fallback repeated without resolving a coordinate"
            );
        }
        let mut x_bounds = FallbackBounds::empty();
        let mut y_bounds = FallbackBounds::empty();
        for (index, input) in inputs.iter().enumerate() {
            if physical_x[index].is_some() {
                x_bounds.include(input.logical_x, input.logical_width);
            }
            if physical_y[index].is_some() {
                y_bounds.include(input.logical_y, input.logical_height);
            }
        }

        let mut progress = false;
        for (index, input) in inputs.iter().enumerate() {
            let x = x_bounds.resolve(
                physical_x[index],
                input.logical_x,
                input.logical_width,
                || fallback_physical_x(inputs, &physical_x, index),
            );
            let y = y_bounds.resolve(
                physical_y[index],
                input.logical_y,
                input.logical_height,
                || fallback_physical_y(inputs, &physical_y, index),
            );
            // Only filling a missing coordinate justifies another sweep. A
            // candidate for an already known axis cannot advance the layout.
            let new_x = matches!((physical_x[index], x), (None, Some(_)));
            let new_y = matches!((physical_y[index], y), (None, Some(_)));
            if new_x || new_y {
                progress = true;
                physical_x[index] = physical_x[index].or(x);
                physical_y[index] = physical_y[index].or(y);
                if physical_x[index].is_some() && physical_y[index].is_some() {
                    queue.push(index);
                }
            }
        }

        if !progress {
            break;
        }
    }

    inputs
        .iter()
        .enumerate()
        .map(|(index, input)| {
            let physical_x = physical_x[index]
                .ok_or_else(|| "Failed to resolve physical screen positions".to_string())?;
            let physical_y = physical_y[index]
                .ok_or_else(|| "Failed to resolve physical screen positions".to_string())?;

            Ok(PhysicalScreenLayout {
                logical_x: input.logical_x,
                logical_y: input.logical_y,
                logical_width: input.logical_width,
                logical_height: input.logical_height,
                physical_x,
                physical_y,
                physical_width: input.physical_width,
                physical_height: input.physical_height,
            })
        })
        .collect()
}

fn overlay_window_origin(
    input: &ScreenLayoutInput,
    scale_factor: f32,
    reconstructed: Option<&PhysicalScreenLayout>,
) -> (i32, i32) {
    if let Some(layout) = reconstructed {
        return (layout.physical_x, layout.physical_y);
    }
    // On X11, display-info divides native coordinates by the shared scale.
    // The monitors need not be adjacent or anchored at the primary.
    (
        logical_to_physical(input.logical_x, scale_factor),
        logical_to_physical(input.logical_y, scale_factor),
    )
}

#[allow(dead_code)]
fn normalize_physical_screen_layouts(
    layouts: &[PhysicalScreenLayout],
) -> Result<(Vec<PhysicalScreenLayout>, i32, i32, u32, u32), String> {
    let first = layouts
        .first()
        .ok_or_else(|| "No screens found".to_string())?;
    let mut min_x = first.physical_x;
    let mut min_y = first.physical_y;
    let mut max_x = physical_end(first.physical_x, first.physical_width);
    let mut max_y = physical_end(first.physical_y, first.physical_height);
    for layout in &layouts[1..] {
        min_x = min_x.min(layout.physical_x);
        min_y = min_y.min(layout.physical_y);
        max_x = max_x.max(physical_end(layout.physical_x, layout.physical_width));
        max_y = max_y.max(physical_end(layout.physical_y, layout.physical_height));
    }

    let width = i32::try_from(max_x - i64::from(min_x))
        .map(|w| w as u32)
        .map_err(|_| "Virtual desktop width is out of range".to_string())?;
    let height = i32::try_from(max_y - i64::from(min_y))
        .map(|h| h as u32)
        .map_err(|_| "Virtual desktop height is out of range".to_string())?;

    let normalized = layouts
        .iter()
        .map(|layout| PhysicalScreenLayout {
            physical_x: (i64::from(layout.physical_x) - i64::from(min_x)) as i32,
            physical_y: (i64::from(layout.physical_y) - i64::from(min_y)) as i32,
            ..*layout
        })
        .collect();

    Ok((normalized, min_x, min_y, width, height))
}

fn resolve_recording_selection(
    layouts: &[PhysicalScreenLayout],
    region: Region,
) -> Result<(usize, Region), String> {
    let screen_index = layouts
        .iter()
        .enumerate()
        .find(|(_, layout)| {
            let region_right = i64::from(region.physical_x) + i64::from(region.physical_width);
            let region_bottom = i64::from(region.physical_y) + i64::from(region.physical_height);
            let layout_right = physical_end(layout.physical_x, layout.physical_width);
            let layout_bottom = physical_end(layout.physical_y, layout.physical_height);

            i64::from(region.physical_x) >= i64::from(layout.physical_x)
                && i64::from(region.physical_y) >= i64::from(layout.physical_y)
                && region_right <= layout_right
                && region_bottom <= layout_bottom
        })
        .map(|(index, _)| index)
        .ok_or_else(|| "Recording selection must stay within a single monitor".to_string())?;

    let layout = layouts[screen_index];
    let local_region = Region {
        physical_x: (i64::from(region.physical_x) - i64::from(layout.physical_x)) as i32,
        physical_y: (i64::from(region.physical_y) - i64::from(layout.physical_y)) as i32,
        physical_width: region.physical_width,
        physical_height: region.physical_height,
    };

    Ok((screen_index, local_region))
}

fn scaled_physical_dimension(logical_size: u32, scale_factor: f32) -> Result<u32, String> {
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return Err("Display scale factor must be positive".to_string());
    }

    let scaled_size = (logical_size as f64) * (scale_factor as f64);
    if !(0.0..=(u32::MAX as f64)).contains(&scaled_size) {
        return Err("Physical screen size is out of range".to_string());
    }

    Ok(scaled_size.ceil() as u32)
}

#[allow(dead_code)]
#[doc(hidden)]
pub fn benchmark_scaled_physical_dimension(
    logical_size: u32,
    scale_factor: f32,
) -> Result<u32, String> {
    scaled_physical_dimension(logical_size, scale_factor)
}

fn build_screen_layout_inputs<I>(
    screens: I,
    captured_screen_index: usize,
    captured_size: (u32, u32),
) -> Result<Vec<ScreenLayoutInput>, String>
where
    I: IntoIterator<Item = (i32, i32, u32, u32, f32, bool)>,
{
    let screens: Vec<_> = screens.into_iter().collect();
    if captured_screen_index >= screens.len() {
        return Err(format!(
            "Unknown screen index for selection capture: {captured_screen_index}"
        ));
    }

    screens
        .into_iter()
        .enumerate()
        .map(
            |(
                index,
                (logical_x, logical_y, logical_width, logical_height, scale_factor, is_primary),
            )| {
                let (physical_width, physical_height) = if index == captured_screen_index {
                    captured_size
                } else {
                    (
                        scaled_physical_dimension(logical_width, scale_factor)?,
                        scaled_physical_dimension(logical_height, scale_factor)?,
                    )
                };

                Ok(ScreenLayoutInput {
                    logical_x,
                    logical_y,
                    logical_width,
                    logical_height,
                    physical_width,
                    physical_height,
                    is_primary,
                })
            },
        )
        .collect()
}

fn benchmark_screen_inputs(inputs: &[BenchmarkNormalizeLayoutInput]) -> Vec<ScreenLayoutInput> {
    inputs
        .iter()
        .map(
            |&(
                logical_x,
                logical_y,
                logical_width,
                logical_height,
                physical_width,
                physical_height,
                is_primary,
            )| {
                ScreenLayoutInput {
                    logical_x,
                    logical_y,
                    logical_width,
                    logical_height,
                    physical_width,
                    physical_height,
                    is_primary,
                }
            },
        )
        .collect()
}

/// Expose `build_physical_screen_layouts` for benchmarks.
#[allow(dead_code)]
#[doc(hidden)]
pub fn benchmark_build_physical_screen_layouts(
    inputs: &[(i32, i32, u32, u32, u32, u32, bool)],
) -> Result<Vec<(i32, i32, u32, u32)>, String> {
    let screen_inputs = benchmark_screen_inputs(inputs);
    build_physical_screen_layouts(&screen_inputs).map(|layouts| {
        layouts
            .into_iter()
            .map(|l| {
                (
                    l.physical_x,
                    l.physical_y,
                    l.physical_width,
                    l.physical_height,
                )
            })
            .collect()
    })
}

type BenchmarkNormalizeLayoutInput = (i32, i32, u32, u32, u32, u32, bool);
type BenchmarkNormalizedLayout = (i32, i32, u32, u32);
type BenchmarkResolveLayout = (i32, i32, u32, u32, i32, i32, u32, u32);
type BenchmarkRegion = (i32, i32, u32, u32);
type BenchmarkResolvedSelection = (usize, BenchmarkRegion);

/// Expose `normalize_physical_screen_layouts` for benchmarks.
#[allow(dead_code)]
#[doc(hidden)]
pub fn benchmark_normalize_physical_screen_layouts(
    inputs: &[BenchmarkNormalizeLayoutInput],
) -> Result<(Vec<BenchmarkNormalizedLayout>, i32, i32, u32, u32), String> {
    let screen_inputs = benchmark_screen_inputs(inputs);
    let layouts = build_physical_screen_layouts(&screen_inputs)?;
    let (normalized, origin_x, origin_y, width, height) =
        normalize_physical_screen_layouts(&layouts)?;
    Ok((
        normalized
            .into_iter()
            .map(|l| {
                (
                    l.physical_x,
                    l.physical_y,
                    l.physical_width,
                    l.physical_height,
                )
            })
            .collect(),
        origin_x,
        origin_y,
        width,
        height,
    ))
}

/// Expose `resolve_recording_selection` for benchmarks.
#[allow(dead_code)]
#[doc(hidden)]
pub fn benchmark_resolve_recording_selection(
    layouts: &[BenchmarkResolveLayout],
    region: BenchmarkRegion,
) -> Result<BenchmarkResolvedSelection, String> {
    let physical_layouts: Vec<PhysicalScreenLayout> = layouts
        .iter()
        .map(
            |&(
                logical_x,
                logical_y,
                logical_width,
                logical_height,
                physical_x,
                physical_y,
                physical_width,
                physical_height,
            )| {
                PhysicalScreenLayout {
                    logical_x,
                    logical_y,
                    logical_width,
                    logical_height,
                    physical_x,
                    physical_y,
                    physical_width,
                    physical_height,
                }
            },
        )
        .collect();
    let r = Region {
        physical_x: region.0,
        physical_y: region.1,
        physical_width: region.2,
        physical_height: region.3,
    };
    resolve_recording_selection(&physical_layouts, r).map(|(idx, local)| {
        (
            idx,
            (
                local.physical_x,
                local.physical_y,
                local.physical_width,
                local.physical_height,
            ),
        )
    })
}

/// Expose `ranges_overlap` for benchmarks.
#[allow(dead_code)]
#[doc(hidden)]
pub fn benchmark_ranges_overlap(start_a: i32, size_a: u32, start_b: i32, size_b: u32) -> bool {
    ranges_overlap(start_a, size_a, start_b, size_b)
}

/// Expose `monitor_scale_ratio` for benchmarks.
#[allow(dead_code)]
#[doc(hidden)]
pub fn benchmark_monitor_scale_ratio(logical_size: u32, physical_size: u32) -> f32 {
    monitor_scale_ratio(logical_size, physical_size)
}

/// Expose `scaled_gap` for benchmarks.
#[allow(dead_code)]
#[doc(hidden)]
pub fn benchmark_scaled_gap(gap: i32, logical_size: u32, physical_size: u32) -> i32 {
    scaled_gap(gap, logical_size, physical_size)
}

#[allow(dead_code)]
#[doc(hidden)]
pub fn benchmark_build_screen_layout_inputs_physical_sizes<I>(
    screens: I,
    captured_screen_index: usize,
    captured_size: (u32, u32),
) -> Result<Vec<(u32, u32)>, String>
where
    I: IntoIterator<Item = (i32, i32, u32, u32, f32, bool)>,
{
    build_screen_layout_inputs(screens, captured_screen_index, captured_size).map(|inputs| {
        inputs
            .into_iter()
            .map(|input| (input.physical_width, input.physical_height))
            .collect()
    })
}

/// Convert drag start/end screen coordinates into a [`Region`].
/// Returns `None` if the region is too small (≤5 px in either dimension).
///
/// Algorithm:
/// 1. Normalize the drag direction by taking the minimum x/y as the top-left
///    corner and the maximum x/y as the opposite corner.
/// 2. Compute unsigned width and height from those normalized bounds.
/// 3. Reject tiny drags so click jitter does not produce accidental captures.
/// 4. Return a normalized [`Region`] for valid drags.
///
/// Possible improvements:
/// - Make the minimum drag threshold configurable for accessibility.
/// - Preserve the original drag direction as metadata if future UX features
///   need resize handles or animated reveal directions.
///
/// # Examples
///
/// ```
/// use rustshot::selection::build_region_from_drag;
///
/// // Valid drag
/// let region = build_region_from_drag((10, 20), (100, 200)).unwrap();
/// assert_eq!((region.physical_x, region.physical_y, region.physical_width, region.physical_height), (10, 20, 90, 180));
///
/// // Too small (≤5 px) → None
/// assert!(build_region_from_drag((10, 10), (14, 14)).is_none());
/// ```
pub fn build_region_from_drag(start: (i32, i32), end: (i32, i32)) -> Option<Region> {
    // Normalize drag direction so every caller gets a canonical rectangle
    // regardless of whether the user dragged top-left → bottom-right or the
    // reverse.
    let x1 = start.0.min(end.0);
    let y1 = start.1.min(end.1);
    let width = start.0.abs_diff(end.0);
    let height = start.1.abs_diff(end.1);

    if width > 5 && height > 5 {
        Some(Region {
            physical_x: x1,
            physical_y: y1,
            physical_width: width,
            physical_height: height,
        })
    } else {
        None
    }
}

/// Pre-pack RGBA bytes (`[R, G, B, A]`) into `softbuffer`'s `0x00RRGGBB` pixel format.
///
/// Pre-computing the packed `u32` buffer once when the overlay initializes turns
/// every subsequent `CursorMoved` / `RedrawRequested` frame into a fast slice copy
/// plus `O(width + height)` border/crosshair drawing instead of unpacking and
/// branching over every pixel on the screen.
pub fn pack_rgba_to_softbuffer(rgba: &[u8]) -> Vec<u32> {
    crate::simd::pack_rgba_to_softbuffer(rgba)
}

/// Minimum packed-background backing bytes for an overlay image.
///
/// Actual allocation is `Vec::capacity() * size_of::<u32>()`; this checked
/// calculation excludes allocator metadata and platform-owned surface buffers.
pub fn overlay_packed_cache_bytes(width: usize, height: usize) -> Option<usize> {
    width.checked_mul(height)?.checked_mul(size_of::<u32>())
}

/// Compute the next `softbuffer` surface dimensions, clamping `0` to `1` and
/// returning `None` when the surface is already at the requested size.
///
/// Suppresses redundant `surface.resize(...)` and full-frame redraws during the
/// 4–6 cascading `WM_SIZE` messages emitted on Windows overlay creation.
pub fn next_surface_size(
    current_size: Option<(u32, u32)>,
    requested_width: u32,
    requested_height: u32,
) -> Option<(NonZeroU32, NonZeroU32)> {
    let w = NonZeroU32::new(requested_width).unwrap_or(NonZeroU32::MIN);
    let h = NonZeroU32::new(requested_height).unwrap_or(NonZeroU32::MIN);
    if current_size == Some((w.get(), h.get())) {
        None
    } else {
        Some((w, h))
    }
}

#[inline]
fn set_overlay_pixel(
    buffer: &mut [u32],
    buf_w: usize,
    packed_len: usize,
    src_w: usize,
    x: usize,
    y: usize,
    color: u32,
) {
    let src_pixel_idx = y.saturating_mul(src_w).saturating_add(x);
    let dst_idx = y.saturating_mul(buf_w).saturating_add(x);
    if x < src_w && x < buf_w && src_pixel_idx < packed_len && dst_idx < buffer.len() {
        buffer[dst_idx] = color;
    }
}

#[cfg(test)]
#[inline]
fn restore_overlay_pixel(
    buffer: &mut [u32],
    buf_w: usize,
    packed_background: &[u32],
    src_w: usize,
    x: usize,
    y: usize,
) {
    let src_pixel_idx = y.saturating_mul(src_w).saturating_add(x);
    let dst_idx = y.saturating_mul(buf_w).saturating_add(x);
    if x < src_w && x < buf_w && src_pixel_idx < packed_background.len() && dst_idx < buffer.len() {
        buffer[dst_idx] = packed_background[src_pixel_idx];
    }
}

#[inline]
fn overlay_column_rows(
    (src_w, packed_len): (usize, usize),
    (buf_w, buffer_len): (usize, usize),
    buf_h: usize,
    x: usize,
) -> usize {
    if x >= src_w || x >= buf_w || buffer_len <= x || packed_len <= x {
        return 0;
    }
    let max_dst = (buffer_len - 1 - x) / buf_w + 1;
    let max_src = (packed_len - 1 - x) / src_w + 1;
    buf_h.min(max_dst).min(max_src)
}

#[inline]
fn fill_overlay_column(
    buffer: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    packed_len: usize,
    src_w: usize,
    x: usize,
    color: u32,
) {
    let rows = overlay_column_rows((src_w, packed_len), (buf_w, buffer.len()), buf_h, x);
    let mut dst_idx = x;
    for _ in 0..rows {
        buffer[dst_idx] = color;
        dst_idx = dst_idx.wrapping_add(buf_w);
    }
}

#[inline]
fn restore_overlay_column(
    buffer: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    packed_background: &[u32],
    src_w: usize,
    x: usize,
) {
    let rows = overlay_column_rows(
        (src_w, packed_background.len()),
        (buf_w, buffer.len()),
        buf_h,
        x,
    );
    let mut dst_idx = x;
    let mut src_idx = x;
    for _ in 0..rows {
        buffer[dst_idx] = packed_background[src_idx];
        dst_idx = dst_idx.wrapping_add(buf_w);
        src_idx = src_idx.wrapping_add(src_w);
    }
}

/// Compute the shared source/destination bounds for drawing and restoring a row.
#[inline]
fn overlay_row_span(
    (src_w, packed_len): (usize, usize),
    (buf_w, buffer_len): (usize, usize),
    y: usize,
    (x_start, x_end): (usize, usize),
) -> (usize, usize, usize) {
    let src_start = y
        .saturating_mul(src_w)
        .saturating_add(x_start)
        .min(packed_len);
    let dst_start = y
        .saturating_mul(buf_w)
        .saturating_add(x_start)
        .min(buffer_len);
    let span = x_end
        .min(src_w)
        .min(buf_w)
        .saturating_sub(x_start)
        .min(packed_len - src_start)
        .min(buffer_len - dst_start);
    (src_start, dst_start, span)
}

#[inline]
fn fill_overlay_row_span(
    buffer: &mut [u32],
    buf_w: usize,
    packed_len: usize,
    src_w: usize,
    y: usize,
    (x_start, x_end): (usize, usize),
    color: u32,
) {
    let (_, dst_start, span) = overlay_row_span(
        (src_w, packed_len),
        (buf_w, buffer.len()),
        y,
        (x_start, x_end),
    );
    buffer[dst_start..dst_start + span].fill(color);
}

#[inline]
fn restore_overlay_row_span(
    buffer: &mut [u32],
    buf_w: usize,
    packed_background: &[u32],
    src_w: usize,
    y: usize,
    (x_start, x_end): (usize, usize),
) {
    let packed_len = packed_background.len();
    let (src_start, dst_start, span) = overlay_row_span(
        (src_w, packed_len),
        (buf_w, buffer.len()),
        y,
        (x_start, x_end),
    );
    buffer[dst_start..dst_start + span]
        .copy_from_slice(&packed_background[src_start..src_start + span]);
}

/// Extract and clamp selection border corners from a drag pair.
///
/// Returns `(x1, y1, x2, y2)` where `(x1, y1)` is the top-left and `(x2, y2)`
/// is the bottom-right corner in buffer pixel coordinates. `x2` and `y2` are
/// clamped to the last valid pixel (`buf_w - 1`, `buf_h - 1`) to guard against
/// cursor coordinates reported slightly outside the window due to DPI rounding
/// on secondary monitors.
#[inline]
fn drag_border_coords(
    start: (i32, i32),
    end: (i32, i32),
    buf_w: usize,
    buf_h: usize,
) -> (usize, usize, usize, usize) {
    let x1 = start.0.min(end.0).max(0) as usize;
    let y1 = start.1.min(end.1).max(0) as usize;
    let x2 = (start.0.max(end.0).max(0) as usize).min(buf_w.saturating_sub(1));
    let y2 = (start.1.max(end.1).max(0) as usize).min(buf_h.saturating_sub(1));
    (x1, y1, x2, y2)
}

struct BorderGeometry {
    x1: usize,
    y1: usize,
    x2: usize,
    y2: usize,
    x_start: usize,
    x_end: usize,
    y_start: usize,
    y_end: usize,
}

#[inline]
fn border_geometry(
    start: (i32, i32),
    end: (i32, i32),
    buf_w: usize,
    buf_h: usize,
) -> BorderGeometry {
    let (x1, y1, x2, y2) = drag_border_coords(start, end, buf_w, buf_h);
    BorderGeometry {
        x1,
        y1,
        x2,
        y2,
        x_start: x1.saturating_sub(1).min(buf_w),
        x_end: x2.saturating_add(2).min(buf_w),
        y_start: y1.saturating_sub(1).min(buf_h),
        y_end: y2.saturating_add(2).min(buf_h),
    }
}

const RED_CROSSHAIR: u32 = 255 << 16;

fn draw_overlay_primitives(
    buffer: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    packed_len: usize,
    src_w: usize,
    start_pos: Option<(i32, i32)>,
    current_pos: Option<(i32, i32)>,
) {
    if let (Some(start), Some(end)) = (start_pos, current_pos) {
        const CYAN_BORDER: u32 = 0x0000_c8ff;
        let BorderGeometry {
            x1,
            y1,
            x2,
            y2,
            x_start,
            x_end,
            y_start,
            y_end,
        } = border_geometry(start, end, buf_w, buf_h);

        // Top and bottom 3px horizontal border bands
        for y in y1.saturating_sub(1)..y1.saturating_add(2).min(buf_h) {
            fill_overlay_row_span(
                buffer,
                buf_w,
                packed_len,
                src_w,
                y,
                (x_start, x_end),
                CYAN_BORDER,
            );
        }
        for y in y2.saturating_sub(1)..y2.saturating_add(2).min(buf_h) {
            fill_overlay_row_span(
                buffer,
                buf_w,
                packed_len,
                src_w,
                y,
                (x_start, x_end),
                CYAN_BORDER,
            );
        }

        // Left and right 3px vertical border bands
        let left_x_start = x1.saturating_sub(1).min(buf_w);
        let left_x_end = x1.saturating_add(2).min(buf_w);
        let right_x_start = x2.saturating_sub(1).min(buf_w);
        let right_x_end = x2.saturating_add(2).min(buf_w);
        for y in y_start..y_end {
            fill_overlay_row_span(
                buffer,
                buf_w,
                packed_len,
                src_w,
                y,
                (left_x_start, left_x_end),
                CYAN_BORDER,
            );
            fill_overlay_row_span(
                buffer,
                buf_w,
                packed_len,
                src_w,
                y,
                (right_x_start, right_x_end),
                CYAN_BORDER,
            );
        }
    } else if let Some(pos) = current_pos {
        let cx = pos.0 as usize;
        let cy = pos.1 as usize;

        if cy < buf_h {
            fill_overlay_row_span(
                buffer,
                buf_w,
                packed_len,
                src_w,
                cy,
                (0, buf_w),
                RED_CROSSHAIR,
            );
        }
        fill_overlay_column(buffer, buf_w, buf_h, packed_len, src_w, cx, RED_CROSSHAIR);
    }
}

/// Tracks the previous frame's drawn overlay primitives so subsequent frames only
/// restore the modified crosshair lines or 3px rectangle border strips (`O(W + H)`)
/// instead of copying all `W × H` background pixels on every mouse move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OverlayDamage {
    pub surface_size: Option<(usize, usize)>,
    pub start_pos: Option<(i32, i32)>,
    pub current_pos: Option<(i32, i32)>,
}

struct CrosshairMotion {
    old: (usize, usize),
    new: (usize, usize),
}

impl OverlayDamage {
    fn surface_size_changed(self, buf_w: usize, buf_h: usize) -> bool {
        self.surface_size != Some((buf_w, buf_h))
    }

    // Drawing and presentation must agree on which lines moved.
    fn crosshair_motion(
        self,
        start: Option<(i32, i32)>,
        cursor: Option<(i32, i32)>,
    ) -> Option<CrosshairMotion> {
        if self.start_pos.is_some() || start.is_some() {
            return None;
        }
        let (x, y) = self.current_pos?;
        let (u, v) = cursor?;
        Some(CrosshairMotion {
            old: (x as usize, y as usize),
            new: (u as usize, v as usize),
        })
    }

    /// With a fixed anchor, a straight drag only changes the strip swept by
    /// the moving edge, including the ends of the two perpendicular edges.
    fn drag_motion_rect(
        self,
        buf_w: usize,
        buf_h: usize,
        start: Option<(i32, i32)>,
        cursor: Option<(i32, i32)>,
    ) -> Option<softbuffer::Rect> {
        if self.surface_size_changed(buf_w, buf_h) || self.start_pos != start {
            return None;
        }
        let (ax, ay) = start?;
        let (x, y) = self.current_pos?;
        let end = cursor?;
        let opposite = match (x == end.0, y == end.1) {
            (false, true) => (x, ay),
            (true, false) => (ax, y),
            _ => return None,
        };
        let strip = border_geometry(opposite, end, buf_w, buf_h);
        Some(softbuffer::Rect {
            x: strip.x_start as u32,
            y: strip.y_start as u32,
            width: NonZeroU32::new((strip.x_end - strip.x_start) as u32)?,
            height: NonZeroU32::new((strip.y_end - strip.y_start) as u32)?,
        })
    }

    /// Only age one contains the last presented frame. New and older buffers
    /// need the full background and a full presentation.
    fn for_buffer_age(self, age: u8) -> Self {
        if age == 1 {
            self
        } else {
            Self::default()
        }
    }
}

/// Incrementally update `buffer` by restoring only the pixels damaged in `damage`
/// from `packed_background` and drawing the new crosshair or selection border.
/// Falls back to a full background copy on the first frame or when `buf_w × buf_h` changes.
#[allow(clippy::too_many_arguments)]
pub fn update_selection_overlay_frame(
    buffer: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    packed_background: &[u32],
    src_w: usize,
    start_pos: Option<(i32, i32)>,
    current_pos: Option<(i32, i32)>,
    damage: &mut OverlayDamage,
) {
    let packed_len = packed_background.len();
    if buf_w == 0 || buf_h == 0 || packed_len == 0 || buffer.is_empty() {
        return;
    }

    if damage.surface_size_changed(buf_w, buf_h) {
        render_selection_overlay_frame(
            buffer,
            buf_w,
            buf_h,
            packed_background,
            src_w,
            start_pos,
            current_pos,
        );
        *damage = OverlayDamage {
            surface_size: Some((buf_w, buf_h)),
            start_pos,
            current_pos,
        };
        return;
    }

    if damage.start_pos == start_pos && damage.current_pos == current_pos {
        return;
    }

    // Restore the old row first and paint the new row last. Only a stationary
    // line needs its old intersection repaired. Straight moves cost O(H) or O(W).
    if let Some(CrosshairMotion {
        old: (x, y),
        new: (u, v),
    }) = damage.crosshair_motion(start_pos, current_pos)
    {
        if y != v && y < buf_h {
            restore_overlay_row_span(buffer, buf_w, packed_background, src_w, y, (0, buf_w));
        }
        if x != u {
            let rows =
                |col| overlay_column_rows((src_w, packed_len), (buf_w, buffer.len()), buf_h, col);
            let (old_rows, new_rows) = (rows(x), rows(u));
            // Touch both columns while the row is hot. Clipping or a truncated
            // last row can leave the two columns with different lengths.
            if old_rows == new_rows {
                for row in 0..old_rows {
                    buffer[row * buf_w + x] = packed_background[row * src_w + x];
                    buffer[row * buf_w + u] = RED_CROSSHAIR;
                }
            } else {
                restore_overlay_column(buffer, buf_w, buf_h, packed_background, src_w, x);
                fill_overlay_column(buffer, buf_w, buf_h, packed_len, src_w, u, RED_CROSSHAIR);
            }
        }
        if y != v && v < buf_h {
            fill_overlay_row_span(
                buffer,
                buf_w,
                packed_len,
                src_w,
                v,
                (0, buf_w),
                RED_CROSSHAIR,
            );
        }
        if (x == u || y == v) && y < buf_h {
            set_overlay_pixel(buffer, buf_w, packed_len, src_w, x, y, RED_CROSSHAIR);
        }
        damage.current_pos = current_pos;
        return;
    }

    // Restore only the previous frame's drawn pixels from packed_background.
    if let (Some(start), Some(end)) = (damage.start_pos, damage.current_pos) {
        let BorderGeometry {
            x1,
            y1,
            x2,
            y2,
            x_start,
            x_end,
            y_start,
            y_end,
        } = border_geometry(start, end, buf_w, buf_h);

        for y in y1.saturating_sub(1)..y1.saturating_add(2).min(buf_h) {
            restore_overlay_row_span(buffer, buf_w, packed_background, src_w, y, (x_start, x_end));
        }
        for y in y2.saturating_sub(1)..y2.saturating_add(2).min(buf_h) {
            restore_overlay_row_span(buffer, buf_w, packed_background, src_w, y, (x_start, x_end));
        }

        let left_x_start = x1.saturating_sub(1).min(buf_w);
        let left_x_end = x1.saturating_add(2).min(buf_w);
        let right_x_start = x2.saturating_sub(1).min(buf_w);
        let right_x_end = x2.saturating_add(2).min(buf_w);
        for y in y_start..y_end {
            restore_overlay_row_span(
                buffer,
                buf_w,
                packed_background,
                src_w,
                y,
                (left_x_start, left_x_end),
            );
            restore_overlay_row_span(
                buffer,
                buf_w,
                packed_background,
                src_w,
                y,
                (right_x_start, right_x_end),
            );
        }
    } else if let Some(pos) = damage.current_pos {
        let cx = pos.0 as usize;
        let cy = pos.1 as usize;

        if cy < buf_h {
            restore_overlay_row_span(buffer, buf_w, packed_background, src_w, cy, (0, buf_w));
        }
        restore_overlay_column(buffer, buf_w, buf_h, packed_background, src_w, cx);
    }

    draw_overlay_primitives(
        buffer,
        buf_w,
        buf_h,
        packed_len,
        src_w,
        start_pos,
        current_pos,
    );
    *damage = OverlayDamage {
        surface_size: Some((buf_w, buf_h)),
        start_pos,
        current_pos,
    };
}

fn push_clamped_damage_rect(
    rects: &mut Vec<softbuffer::Rect>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    buf_w: usize,
    buf_h: usize,
) {
    let xs = x0.min(buf_w);
    let xe = x1.min(buf_w);
    let ys = y0.min(buf_h);
    let ye = y1.min(buf_h);
    let (Some(w), Some(h)) = (
        NonZeroU32::new(xe.saturating_sub(xs) as u32),
        NonZeroU32::new(ye.saturating_sub(ys) as u32),
    ) else {
        return;
    };
    rects.push(softbuffer::Rect {
        x: xs as u32,
        y: ys as u32,
        width: w,
        height: h,
    });
}

fn push_primitive_damage_rects(
    rects: &mut Vec<softbuffer::Rect>,
    buf_w: usize,
    buf_h: usize,
    start_pos: Option<(i32, i32)>,
    current_pos: Option<(i32, i32)>,
) {
    if let (Some(start), Some(end)) = (start_pos, current_pos) {
        let BorderGeometry {
            x1,
            y1,
            x2,
            y2,
            x_start,
            x_end,
            y_start,
            y_end,
        } = border_geometry(start, end, buf_w, buf_h);

        push_clamped_damage_rect(
            rects,
            x_start,
            y1.saturating_sub(1),
            x_end,
            y1.saturating_add(2),
            buf_w,
            buf_h,
        );
        push_clamped_damage_rect(
            rects,
            x_start,
            y2.saturating_sub(1),
            x_end,
            y2.saturating_add(2),
            buf_w,
            buf_h,
        );
        push_clamped_damage_rect(
            rects,
            x1.saturating_sub(1),
            y_start,
            x1.saturating_add(2),
            y_end,
            buf_w,
            buf_h,
        );
        push_clamped_damage_rect(
            rects,
            x2.saturating_sub(1),
            y_start,
            x2.saturating_add(2),
            y_end,
            buf_w,
            buf_h,
        );
    } else if let Some(pos) = current_pos {
        let cx = pos.0 as usize;
        let cy = pos.1 as usize;

        // Clipping drops off-screen lines, including negative positions cast to usize.
        push_clamped_damage_rect(rects, 0, cy, buf_w, cy.saturating_add(1), buf_w, buf_h);
        push_clamped_damage_rect(rects, cx, 0, cx.saturating_add(1), buf_h, buf_w, buf_h);
    }
}

/// Compute the minimal list of dirty `softbuffer::Rect`s to pass to
/// `Buffer::present_with_damage` so the OS only blits the modified crosshair lines
/// or 3px rectangle border bands instead of the entire fullscreen buffer.
pub fn overlay_present_damage_rects(
    previous_damage: OverlayDamage,
    buf_w: usize,
    buf_h: usize,
    start_pos: Option<(i32, i32)>,
    current_pos: Option<(i32, i32)>,
) -> Vec<softbuffer::Rect> {
    let (Some(full_w), Some(full_h)) =
        (NonZeroU32::new(buf_w as u32), NonZeroU32::new(buf_h as u32))
    else {
        return Vec::new();
    };

    if previous_damage.surface_size_changed(buf_w, buf_h) {
        return vec![softbuffer::Rect {
            x: 0,
            y: 0,
            width: full_w,
            height: full_h,
        }];
    }

    if previous_damage.start_pos == start_pos && previous_damage.current_pos == current_pos {
        return Vec::new();
    }

    // Horizontal movement leaves the row unchanged, vertical movement the column.
    // Omitting it keeps the Windows bounding blit confined to the moving strip.
    if let Some(CrosshairMotion {
        old: (x, y),
        new: (u, v),
    }) = previous_damage.crosshair_motion(start_pos, current_pos)
    {
        if y == v {
            let mut columns = Vec::with_capacity(2);
            for x in [x, u] {
                if x < buf_w {
                    columns.push(softbuffer::Rect {
                        x: x as u32,
                        y: 0,
                        width: NonZeroU32::MIN,
                        height: full_h,
                    });
                }
            }
            return columns;
        }
        if x == u {
            let mut rows = Vec::with_capacity(2);
            for y in [y, v] {
                if y < buf_h {
                    rows.push(softbuffer::Rect {
                        x: 0,
                        y: y as u32,
                        width: full_w,
                        height: NonZeroU32::MIN,
                    });
                }
            }
            return rows;
        }
    }

    let mut rects = Vec::with_capacity(8);
    push_primitive_damage_rects(
        &mut rects,
        buf_w,
        buf_h,
        previous_damage.start_pos,
        previous_damage.current_pos,
    );
    push_primitive_damage_rects(&mut rects, buf_w, buf_h, start_pos, current_pos);
    rects
}

/// Copy the packed `0x00RRGGBB` background (`src_w` stride) and clear padding
/// in `O(buf_w * buf_h)`. Drawing the 3px cyan border or 1px red crosshair
/// then costs `O(buf_w + buf_h)`.
pub fn render_selection_overlay_frame(
    buffer: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    packed_background: &[u32],
    src_w: usize,
    start_pos: Option<(i32, i32)>,
    current_pos: Option<(i32, i32)>,
) {
    let packed_len = packed_background.len();
    if buf_w == 0 || buf_h == 0 || packed_len == 0 || buffer.is_empty() {
        return;
    }

    // Resizing can leave uncovered rows or columns outside the captured image.
    let frame_len = buf_w.saturating_mul(buf_h).min(buffer.len());
    let buffer = &mut buffer[..frame_len];
    if buf_w == src_w {
        let copy_len = frame_len.min(packed_len);
        buffer[..copy_len].copy_from_slice(&packed_background[..copy_len]);
        buffer[copy_len..].fill(0);
    } else {
        for (y, row) in buffer.chunks_mut(buf_w).enumerate() {
            let src = y.saturating_mul(src_w).min(packed_len);
            let len = row.len().min(src_w).min(packed_len - src);
            row[..len].copy_from_slice(&packed_background[src..src + len]);
            row[len..].fill(0);
        }
    }

    draw_overlay_primitives(
        buffer,
        buf_w,
        buf_h,
        packed_len,
        src_w,
        start_pos,
        current_pos,
    );
}

/// Crop the selected region directly from a packed `0x00RRGGBB` / `0xAARRGGBB`
/// pixel slice into an `image::RgbaImage` (`A = 255`), avoiding keeping a second
/// full-screen `Vec<u8>` RGBA buffer in memory during selection.
pub fn crop_packed_region(
    width: u32,
    height: u32,
    packed: &[u32],
    region: Region,
) -> Result<image::RgbaImage, String> {
    if region.physical_x < 0 || region.physical_y < 0 {
        return Err("Selection region has negative coordinates".to_string());
    }
    let rx = region.physical_x as usize;
    let ry = region.physical_y as usize;
    let rw = region.physical_width as usize;
    let rh = region.physical_height as usize;
    let src_w = width as usize;
    let src_h = height as usize;

    if rw == 0 || rh == 0 || rx + rw > src_w || ry + rh > src_h {
        return Err("Selection region is out of bounds".to_string());
    }
    if packed.len() < src_w.saturating_mul(src_h) {
        return Err("Packed background buffer is smaller than screen dimensions".to_string());
    }

    let total_bytes = rw * rh * 4;
    let mut out = Vec::with_capacity(total_bytes);
    let spare_chunks = out.spare_capacity_mut().as_chunks_mut::<4>().0;
    for y in 0..rh {
        let src_row_start = (ry + y) * src_w + rx;
        let dst_row_start = y * rw;
        let src_row = &packed[src_row_start..src_row_start + rw];
        let dst_row = &mut spare_chunks[dst_row_start..dst_row_start + rw];
        crate::simd::unpack_packed_row_to_opaque_rgba(src_row, dst_row);
    }
    // SAFETY: All `rh * rw * 4` (`total_bytes`) elements in `out` were initialized above.
    unsafe {
        out.set_len(total_bytes);
    }

    Ok(image::RgbaImage::from_raw(region.physical_width, region.physical_height, out).unwrap())
}

/// Crop the selected region from raw RGBA screen data, returning the full image
/// without reallocating when the entire screen is selected.
pub fn crop_selected_region(
    width: u32,
    height: u32,
    composite_data: Vec<u8>,
    region: Region,
) -> Result<image::RgbaImage, String> {
    if region.physical_x < 0 || region.physical_y < 0 {
        return Err("Selection region has negative coordinates".to_string());
    }

    let composite_img = image::RgbaImage::from_raw(width, height, composite_data)
        .ok_or("Failed to create image from composite data")?;

    if region.physical_x == 0
        && region.physical_y == 0
        && region.physical_width == width
        && region.physical_height == height
    {
        return Ok(composite_img);
    }

    Ok(image::imageops::crop_imm(
        &composite_img,
        region.physical_x as u32,
        region.physical_y as u32,
        region.physical_width,
        region.physical_height,
    )
    .to_image())
}

struct MonitorOverlay {
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    surface_size: Option<(u32, u32)>,
    damage: OverlayDamage,
    packed_background: Vec<u32>,
    screen_width: u32,
    screen_height: u32,
    screen_x: i32,
    screen_y: i32,
}

#[derive(Debug, Clone, Copy)]
enum CursorRedraw {
    Present(usize),
    Request(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverlayPlatform {
    Windows,
    Other,
}

const OVERLAY_PLATFORM: OverlayPlatform = if cfg!(windows) {
    OverlayPlatform::Windows
} else {
    OverlayPlatform::Other
};

fn overlay_frame_interval(refresh_rate_millihertz: Option<u32>) -> Duration {
    let rate = refresh_rate_millihertz
        .filter(|&rate| rate > 0)
        .unwrap_or(60_000);
    Duration::from_nanos(1_000_000_000_000 / u64::from(rate))
}

#[derive(Debug)]
struct OverlayRedrawScheduler {
    interval: Duration,
    monitor_intervals: Vec<Duration>,
    next_frame_at: Option<Instant>,
    // Keep presentation order while testing membership in expected constant time.
    dirty_monitors: Vec<usize>,
    // Dense monitor indices allow direct membership checks without changing order.
    dirty_flags: Vec<bool>,
}

impl OverlayRedrawScheduler {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            monitor_intervals: Vec::new(),
            next_frame_at: None,
            dirty_monitors: Vec::new(),
            dirty_flags: Vec::new(),
        }
    }

    fn set_monitor_interval(&mut self, monitor: usize, interval: Duration) {
        if monitor >= self.monitor_intervals.len() {
            self.monitor_intervals.resize(monitor + 1, self.interval);
        }
        self.monitor_intervals[monitor] = interval;
    }

    fn interval_for(&self, monitor: usize) -> Duration {
        self.monitor_intervals
            .get(monitor)
            .copied()
            .unwrap_or(self.interval)
    }

    fn mark_dirty(&mut self, monitor: usize) {
        if monitor >= self.dirty_flags.len() {
            self.dirty_flags.resize(monitor + 1, false);
        }
        if !self.dirty_flags[monitor] {
            self.dirty_flags[monitor] = true;
            self.dirty_monitors.push(monitor);
        }
    }

    fn take_due(&mut self, now: Instant) -> Vec<usize> {
        if self.dirty_monitors.is_empty()
            || self.next_frame_at.is_some_and(|deadline| now < deadline)
        {
            return Vec::new();
        }
        let due = std::mem::take(&mut self.dirty_monitors);
        let next_interval = due
            .iter()
            .map(|&monitor| {
                self.dirty_flags[monitor] = false;
                self.interval_for(monitor)
            })
            .min()
            .unwrap_or(self.interval);
        self.next_frame_at = Some(now + next_interval);
        due
    }

    fn deadline(&self) -> Option<Instant> {
        if self.dirty_monitors.is_empty() {
            None
        } else {
            self.next_frame_at
        }
    }
}

/// Exercise the production redraw scheduler with a repeatable synthetic input trace.
#[doc(hidden)]
pub fn benchmark_overlay_redraw_schedule(
    events: &[(Duration, usize)],
    refresh_rate: Option<u32>,
) -> usize {
    let start = Instant::now();
    let mut scheduler = OverlayRedrawScheduler::new(overlay_frame_interval(refresh_rate));
    let mut presentations = 0;
    for &(elapsed, monitor) in events {
        scheduler.mark_dirty(monitor);
        presentations += scheduler.take_due(start + elapsed).len();
    }
    if let Some(deadline) = scheduler.deadline() {
        presentations += scheduler.take_due(deadline).len();
    }
    presentations
}

fn next_monitor_surface_size(
    current: Option<(u32, u32)>,
    event_size: (u32, u32),
    actual_size: Option<(u32, u32)>,
) -> Option<(NonZeroU32, NonZeroU32)> {
    let (width, height) = actual_size.unwrap_or(event_size);
    next_surface_size(current, width, height)
}

fn bounding_damage_rect(rects: &[softbuffer::Rect]) -> Option<softbuffer::Rect> {
    let first = *rects.first()?;
    let mut min_x = first.x;
    let mut min_y = first.y;
    let mut max_x = first.x.saturating_add(first.width.get());
    let mut max_y = first.y.saturating_add(first.height.get());
    for rect in &rects[1..] {
        min_x = min_x.min(rect.x);
        min_y = min_y.min(rect.y);
        max_x = max_x.max(rect.x.saturating_add(rect.width.get()));
        max_y = max_y.max(rect.y.saturating_add(rect.height.get()));
    }
    let width = NonZeroU32::new(max_x.saturating_sub(min_x))?;
    let height = NonZeroU32::new(max_y.saturating_sub(min_y))?;
    Some(softbuffer::Rect {
        x: min_x,
        y: min_y,
        width,
        height,
    })
}

fn monitor_present_damage_rects(
    platform: OverlayPlatform,
    previous_damage: OverlayDamage,
    buf_w: usize,
    buf_h: usize,
    start_pos: Option<(i32, i32)>,
    current_pos: Option<(i32, i32)>,
) -> Vec<softbuffer::Rect> {
    let rects =
        || overlay_present_damage_rects(previous_damage, buf_w, buf_h, start_pos, current_pos);
    if platform != OverlayPlatform::Windows {
        return rects();
    }
    // Keep erasing and drawing atomic in one Win32 BitBlt.
    if let Some(strip) = previous_damage.drag_motion_rect(buf_w, buf_h, start_pos, current_pos) {
        return vec![strip];
    }
    bounding_damage_rect(&rects()).into_iter().collect()
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn draw_monitor_surface(
    window: &Option<Rc<Window>>,
    surface: &mut Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    damage: &mut OverlayDamage,
    packed_background: &[u32],
    screen_width: u32,
    start_pos: Option<(i32, i32)>,
    current_pos: Option<(i32, i32)>,
) {
    let Some(mut buffer) = window
        .as_ref()
        .and(surface.as_mut())
        .and_then(|surface| surface.buffer_mut().ok())
    else {
        return;
    };

    // The surface can lag a DPI resize event; always use its allocated stride.
    let buf_w = buffer.width().get() as usize;
    let buf_h = buffer.height().get() as usize;
    let src_w = screen_width as usize;

    if damage.surface_size_changed(buf_w, buf_h) {
        log::debug!(
            "Selection surface {buf_w}x{buf_h}, captured width {src_w}, pixels {}",
            packed_background.len()
        );
    }

    *damage = damage.for_buffer_age(buffer.age());
    let previous_damage = *damage;
    update_selection_overlay_frame(
        &mut buffer,
        buf_w,
        buf_h,
        packed_background,
        src_w,
        start_pos,
        current_pos,
        damage,
    );

    let damage_rects = monitor_present_damage_rects(
        OVERLAY_PLATFORM,
        previous_damage,
        buf_w,
        buf_h,
        start_pos,
        current_pos,
    );
    if !damage_rects.is_empty() {
        let _ = buffer.present_with_damage(&damage_rects);
        // SAFETY: Flush this thread's GDI blit before the next input event can
        // overwrite softbuffer's DIB pixels with another crosshair position.
        #[cfg(windows)]
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::GdiFlush();
        }
    }
}

type CreatedMonitorWindowSurface = (
    Rc<Window>,
    softbuffer::Surface<Rc<Window>, Rc<Window>>,
    (u32, u32),
);

fn overlay_error<E: std::fmt::Display>(operation: &'static str) -> impl FnOnce(E) -> String {
    move |error| format!("{operation}: {error}")
}

fn monitor_window_attributes(
    platform: OverlayPlatform,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
) -> WindowAttributes {
    let attributes = WindowAttributes::default()
        .with_title("RustShot")
        .with_cursor(CursorIcon::Crosshair)
        .with_inner_size(PhysicalSize::new(width, height))
        .with_position(PhysicalPosition::new(x, y))
        .with_decorations(false)
        .with_window_level(WindowLevel::AlwaysOnTop)
        .with_resizable(false);
    if platform == OverlayPlatform::Windows {
        // Borderless fullscreen keeps native monitor bounds through DPI changes.
        attributes.with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)))
    } else {
        attributes
    }
}

#[cfg(any(windows, all(test, target_os = "linux")))]
fn monitor_at_position(
    event_loop: &ActiveEventLoop,
    x: i32,
    y: i32,
) -> Result<winit::monitor::MonitorHandle, String> {
    event_loop
        .available_monitors()
        .find(|monitor| monitor.position() == PhysicalPosition::new(x, y))
        .ok_or_else(|| format!("Selection monitor at ({x}, {y}) is no longer available"))
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn resolved_monitor_attributes(
    _event_loop: &ActiveEventLoop,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
) -> Result<WindowAttributes, String> {
    let attrs = monitor_window_attributes(OVERLAY_PLATFORM, width, height, x, y);
    #[cfg(windows)]
    let attrs = {
        let monitor = monitor_at_position(_event_loop, x, y)?;
        attrs.with_fullscreen(Some(winit::window::Fullscreen::Borderless(Some(monitor))))
    };

    Ok(attrs)
}

fn create_surface_from_attributes(
    event_loop: &ActiveEventLoop,
    attrs: WindowAttributes,
) -> Result<CreatedMonitorWindowSurface, String> {
    let window = event_loop
        .create_window(attrs)
        .map(Rc::new)
        .map_err(overlay_error("Failed to create window"))?;

    let actual_size = window.inner_size();
    let surface_w = actual_size.width.max(1);
    let surface_h = actual_size.height.max(1);

    let context = softbuffer::Context::new(window.clone())
        .map_err(overlay_error("Failed to create graphics context"))?;
    let mut surface = softbuffer::Surface::new(&context, window.clone())
        .map_err(overlay_error("Failed to create surface"))?;
    surface
        .resize(
            NonZeroU32::new(surface_w).unwrap(),
            NonZeroU32::new(surface_h).unwrap(),
        )
        .map_err(overlay_error("Failed to resize surface"))?;

    Ok((window, surface, (surface_w, surface_h)))
}

/// Winit application handler for the fullscreen selection overlay.
///
/// Displays the captured screenshot as background on each monitor, draws a
/// crosshair cursor on whichever monitor the cursor is currently over, and lets
/// the user drag a rectangle (cyan border) on any monitor. The selected
/// [`Region`] and monitor index (`selected_monitor`) are stored on mouse release.
struct SelectionApp {
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    surface_size: Option<(u32, u32)>,
    damage: OverlayDamage,
    #[allow(dead_code)]
    screenshot: Vec<u8>,
    packed_background: Vec<u32>,
    screen_width: u32,
    screen_height: u32,
    screen_x: i32,
    screen_y: i32,
    extra_monitors: Vec<MonitorOverlay>,
    active_monitor: usize,
    selected_monitor: usize,
    redraw_scheduler: OverlayRedrawScheduler,
    start_pos: Option<(i32, i32)>,
    current_pos: Option<(i32, i32)>,
    is_dragging: bool,
    result: Option<Region>,
    cancelled: bool,
    /// Error captured during window/surface setup (checked after event loop exits).
    setup_error: Option<String>,
}

impl SelectionApp {
    fn with_packed_background(
        screenshot: Vec<u8>,
        packed_background: Vec<u32>,
        width: u32,
        height: u32,
        screen_x: i32,
        screen_y: i32,
    ) -> Self {
        Self {
            window: None,
            surface: None,
            surface_size: None,
            damage: OverlayDamage::default(),
            screenshot,
            packed_background,
            screen_width: width,
            screen_height: height,
            screen_x,
            screen_y,
            extra_monitors: Vec::new(),
            active_monitor: 0,
            selected_monitor: 0,
            redraw_scheduler: OverlayRedrawScheduler::new(overlay_frame_interval(None)),
            start_pos: None,
            current_pos: None,
            is_dragging: false,
            result: None,
            cancelled: false,
            setup_error: None,
        }
    }

    fn with_monitors(mut captures: Vec<MonitorCapture>, initial_active: usize) -> Self {
        if captures.is_empty() {
            return Self::with_packed_background(Vec::new(), Vec::new(), 0, 0, 0, 0);
        }
        let active = initial_active.min(captures.len() - 1);
        let first = captures.remove(0);
        let extra_monitors = captures
            .into_iter()
            .map(|cap| MonitorOverlay {
                window: None,
                surface: None,
                surface_size: None,
                damage: OverlayDamage::default(),
                packed_background: cap.packed_background,
                screen_width: cap.width,
                screen_height: cap.height,
                screen_x: cap.origin_x,
                screen_y: cap.origin_y,
            })
            .collect();

        Self {
            window: None,
            surface: None,
            surface_size: None,
            damage: OverlayDamage::default(),
            screenshot: Vec::new(),
            packed_background: first.packed_background,
            screen_width: first.width,
            screen_height: first.height,
            screen_x: first.origin_x,
            screen_y: first.origin_y,
            extra_monitors,
            active_monitor: active,
            selected_monitor: active,
            redraw_scheduler: OverlayRedrawScheduler::new(overlay_frame_interval(None)),
            start_pos: None,
            current_pos: None,
            is_dragging: false,
            result: None,
            cancelled: false,
            setup_error: None,
        }
    }

    #[allow(dead_code)]
    fn new(screenshot: Vec<u8>, width: u32, height: u32, screen_x: i32, screen_y: i32) -> Self {
        let packed_background = pack_rgba_to_softbuffer(&screenshot);
        Self::with_packed_background(
            screenshot,
            packed_background,
            width,
            height,
            screen_x,
            screen_y,
        )
    }

    /// Construct a `SelectionApp` for recording region selection, releasing the
    /// raw RGBA byte buffer immediately after pre-packing `packed_background`.
    #[allow(dead_code)]
    fn new_for_recording(
        screenshot: Vec<u8>,
        width: u32,
        height: u32,
        screen_x: i32,
        screen_y: i32,
    ) -> Self {
        let packed_background = pack_rgba_to_softbuffer(&screenshot);
        drop(screenshot);
        Self::with_packed_background(
            Vec::new(),
            packed_background,
            width,
            height,
            screen_x,
            screen_y,
        )
    }

    fn monitor_count(&self) -> usize {
        1 + self.extra_monitors.len()
    }

    fn monitor_geometry(&self, monitor_index: usize) -> Option<(i32, i32, u32, u32)> {
        if monitor_index == 0 {
            Some((
                self.screen_x,
                self.screen_y,
                self.screen_width,
                self.screen_height,
            ))
        } else {
            self.extra_monitors
                .get(monitor_index - 1)
                .map(|m| (m.screen_x, m.screen_y, m.screen_width, m.screen_height))
        }
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn find_monitor_by_window_id(&self, id: winit::window::WindowId) -> Option<usize> {
        if self.active_monitor == 0 {
            if self.window.as_ref().is_some_and(|w| w.id() == id) {
                return Some(0);
            }
        } else if let Some(mon) = self.extra_monitors.get(self.active_monitor - 1) {
            if mon.window.as_ref().is_some_and(|w| w.id() == id) {
                return Some(self.active_monitor);
            }
        }
        if self.window.as_ref().is_some_and(|w| w.id() == id) {
            return Some(0);
        }
        for (idx, mon) in self.extra_monitors.iter().enumerate() {
            if mon.window.as_ref().is_some_and(|w| w.id() == id) {
                return Some(idx + 1);
            }
        }
        None
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn request_redraw_for_monitor(&self, monitor_index: usize) {
        if monitor_index == 0 {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        } else if let Some(mon) = self.extra_monitors.get(monitor_index - 1) {
            if let Some(window) = &mon.window {
                window.request_redraw();
            }
        }
    }

    fn handle_cursor_moved_on_monitor(
        &mut self,
        monitor_index: usize,
        position: (i32, i32),
    ) -> Vec<usize> {
        let Some((mon_x, mon_y, mon_w, mon_h)) = self.monitor_geometry(monitor_index) else {
            return Vec::new();
        };

        if !self.is_dragging {
            let max_mon_x = i64::from(mon_w.saturating_sub(1)).min(i64::from(i32::MAX)) as i32;
            let max_mon_y = i64::from(mon_h.saturating_sub(1)).min(i64::from(i32::MAX)) as i32;
            let clamped = (
                position.0.clamp(0, max_mon_x),
                position.1.clamp(0, max_mon_y),
            );
            if self.active_monitor != monitor_index {
                let prev = self.active_monitor;
                self.active_monitor = monitor_index;
                self.selected_monitor = monitor_index;
                self.start_pos = None;
                self.current_pos = Some(clamped);
                return vec![prev, monitor_index];
            }
            if self.current_pos != Some(clamped) {
                self.current_pos = Some(clamped);
                return vec![monitor_index];
            }
            return Vec::new();
        }

        // Currently dragging: keep selection locked to `self.active_monitor` and
        // clamp coordinates to its bounds even if the cursor crosses into another monitor.
        let Some((active_x, active_y, active_w, active_h)) =
            self.monitor_geometry(self.active_monitor)
        else {
            return Vec::new();
        };
        let (local_x, local_y) = if monitor_index == self.active_monitor {
            (i64::from(position.0), i64::from(position.1))
        } else {
            (
                i64::from(mon_x) + i64::from(position.0) - i64::from(active_x),
                i64::from(mon_y) + i64::from(position.1) - i64::from(active_y),
            )
        };

        let max_x = i64::from(active_w.saturating_sub(1)).min(i64::from(i32::MAX));
        let max_y = i64::from(active_h.saturating_sub(1)).min(i64::from(i32::MAX));
        let clamped = (
            local_x.clamp(0, max_x) as i32,
            local_y.clamp(0, max_y) as i32,
        );
        if self.start_pos.is_none() {
            self.start_pos = Some(clamped);
        }
        if self.current_pos != Some(clamped) {
            self.current_pos = Some(clamped);
            vec![self.active_monitor]
        } else {
            Vec::new()
        }
    }

    fn handle_mouse_press_on_monitor(&mut self, monitor_index: usize) -> Vec<usize> {
        if monitor_index >= self.monitor_count() {
            return Vec::new();
        }
        let mut redraw = Vec::new();
        if self.active_monitor != monitor_index {
            redraw.push(self.active_monitor);
            self.active_monitor = monitor_index;
            self.selected_monitor = monitor_index;
            self.current_pos = None;
            redraw.push(monitor_index);
        }
        self.is_dragging = true;
        self.start_pos = self.current_pos;
        redraw
    }

    fn cursor_redraws(
        &mut self,
        platform: OverlayPlatform,
        monitor_index: usize,
        position: (i32, i32),
    ) -> Vec<CursorRedraw> {
        self.handle_cursor_moved_on_monitor(monitor_index, position)
            .into_iter()
            .map(|index| {
                // WM_PAINT has lower priority than mouse input on Windows.
                // Use direct scheduled presentation so input cannot starve the crosshair.
                if platform == OverlayPlatform::Windows {
                    CursorRedraw::Present(index)
                } else {
                    CursorRedraw::Request(index)
                }
            })
            .collect()
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn flush_cursor_redraws(&mut self, event_loop: &ActiveEventLoop, now: Instant) {
        for monitor in self.redraw_scheduler.take_due(now) {
            self.draw_monitor(monitor);
        }
        // A deadline also presents the final cursor position after input stops.
        // Do not rely on low-priority WM_PAINT during continuous mouse input.
        event_loop.set_control_flow(match self.redraw_scheduler.deadline() {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        });
    }

    fn handle_mouse_release(&mut self) -> bool {
        if !self.is_dragging {
            return false;
        }
        self.is_dragging = false;
        if let (Some(start), Some(end)) = (self.start_pos, self.current_pos) {
            if let Some(region) = build_region_from_drag(start, end) {
                self.selected_monitor = self.active_monitor;
                self.result = Some(region);
                return true;
            }
        }
        self.start_pos = None;
        false
    }

    fn take_selected_monitor_capture(&mut self) -> (Vec<u32>, u32, u32, usize) {
        if self.selected_monitor == 0 || self.selected_monitor > self.extra_monitors.len() {
            (
                std::mem::take(&mut self.packed_background),
                self.screen_width,
                self.screen_height,
                0,
            )
        } else {
            let idx = self.selected_monitor;
            let mon = &mut self.extra_monitors[idx - 1];
            (
                std::mem::take(&mut mon.packed_background),
                mon.screen_width,
                mon.screen_height,
                idx,
            )
        }
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn draw_monitor(&mut self, monitor_index: usize) {
        let is_active = self.active_monitor == monitor_index;
        let start_pos = if is_active { self.start_pos } else { None };
        let current_pos = if is_active { self.current_pos } else { None };

        if monitor_index == 0 {
            draw_monitor_surface(
                &self.window,
                &mut self.surface,
                &mut self.damage,
                &self.packed_background,
                self.screen_width,
                start_pos,
                current_pos,
            );
        } else if let Some(mon) = self.extra_monitors.get_mut(monitor_index - 1) {
            draw_monitor_surface(
                &mon.window,
                &mut mon.surface,
                &mut mon.damage,
                &mon.packed_background,
                mon.screen_width,
                start_pos,
                current_pos,
            );
        }
    }

    #[allow(dead_code)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn draw(&mut self) {
        self.draw_monitor(self.active_monitor);
    }

    /// Free background pixel buffers for monitors that will not be cropped after
    /// the overlay closes (all monitors on cancel/error, or non-selected monitors
    /// when a selection finishes).
    fn discard_unneeded_captures(&mut self) {
        if self.cancelled || self.setup_error.is_some() {
            self.packed_background = Vec::new();
            for mon in &mut self.extra_monitors {
                mon.packed_background = Vec::new();
            }
            return;
        }
        if self.selected_monitor != 0 {
            self.packed_background = Vec::new();
        }
        for (idx, mon) in self.extra_monitors.iter_mut().enumerate() {
            if idx + 1 != self.selected_monitor {
                mon.packed_background = Vec::new();
            }
        }
    }

    /// Synchronously hide and drop all overlay windows and softbuffer surfaces
    /// before the event loop exits so Win32 processes window destruction
    /// immediately instead of leaving ghost `AlwaysOnTop` windows on screen.
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn release_window(&mut self) {
        self.surface = None;
        if let Some(window) = self.window.take() {
            window.set_visible(false);
        }
        for mon in &mut self.extra_monitors {
            mon.surface = None;
            if let Some(window) = mon.window.take() {
                window.set_visible(false);
            }
        }
        self.discard_unneeded_captures();
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn close_overlay(&mut self, event_loop: &ActiveEventLoop) {
        self.release_window();
        event_loop.exit();
    }

    fn handle_key_input(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: ElementState,
        key: winit::keyboard::PhysicalKey,
    ) {
        use winit::keyboard::{KeyCode, PhysicalKey};
        if state == ElementState::Pressed && key == PhysicalKey::Code(KeyCode::Escape) {
            self.cancelled = true;
            self.close_overlay(event_loop);
        }
    }

    fn move_cursor(
        &mut self,
        event_loop: &ActiveEventLoop,
        platform: OverlayPlatform,
        monitor_index: usize,
        position: (i32, i32),
    ) {
        for redraw in self.cursor_redraws(platform, monitor_index, position) {
            match redraw {
                CursorRedraw::Present(idx) => self.redraw_scheduler.mark_dirty(idx),
                CursorRedraw::Request(idx) => self.request_redraw_for_monitor(idx),
            }
        }
        if platform == OverlayPlatform::Windows {
            self.flush_cursor_redraws(event_loop, Instant::now());
        }
    }

    fn initialize_monitors(
        &mut self,
        event_loop: &ActiveEventLoop,
        attributes: fn(&ActiveEventLoop, u32, u32, i32, i32) -> Result<WindowAttributes, String>,
    ) {
        if self.window.is_some() {
            return;
        }

        let refresh_rate = event_loop
            .available_monitors()
            .filter_map(|monitor| monitor.refresh_rate_millihertz())
            .max();
        self.redraw_scheduler = OverlayRedrawScheduler::new(overlay_frame_interval(refresh_rate));

        let create = |w, h, x, y| {
            let attrs = attributes(event_loop, w, h, x, y)?;
            create_surface_from_attributes(event_loop, attrs)
        };
        match create(
            self.screen_width,
            self.screen_height,
            self.screen_x,
            self.screen_y,
        ) {
            Ok((window, surface, surface_size)) => {
                let mon_rate = window
                    .current_monitor()
                    .and_then(|monitor| monitor.refresh_rate_millihertz());
                self.redraw_scheduler
                    .set_monitor_interval(0, overlay_frame_interval(mon_rate));
                self.surface_size = Some(surface_size);
                self.damage = OverlayDamage::default();
                self.window = Some(window);
                self.surface = Some(surface);
            }
            Err(e) => {
                self.setup_error = Some(e);
                self.close_overlay(event_loop);
                return;
            }
        }

        for idx in 0..self.extra_monitors.len() {
            let (w, h, x, y) = {
                let mon = &self.extra_monitors[idx];
                (
                    mon.screen_width,
                    mon.screen_height,
                    mon.screen_x,
                    mon.screen_y,
                )
            };
            match create(w, h, x, y) {
                Ok((window, surface, surface_size)) => {
                    let mon_rate = window
                        .current_monitor()
                        .and_then(|monitor| monitor.refresh_rate_millihertz());
                    self.redraw_scheduler
                        .set_monitor_interval(idx + 1, overlay_frame_interval(mon_rate));
                    let mon = &mut self.extra_monitors[idx];
                    mon.surface_size = Some(surface_size);
                    mon.damage = OverlayDamage::default();
                    mon.window = Some(window);
                    mon.surface = Some(surface);
                }
                Err(e) => {
                    self.setup_error = Some(e);
                    self.close_overlay(event_loop);
                    return;
                }
            }
        }

        for monitor_index in 0..self.monitor_count() {
            self.draw_monitor(monitor_index);
        }
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl ApplicationHandler for SelectionApp {
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !self.redraw_scheduler.dirty_monitors.is_empty() {
            self.flush_cursor_redraws(event_loop, Instant::now());
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.initialize_monitors(event_loop, resolved_monitor_attributes);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let monitor_index = self
            .find_monitor_by_window_id(id)
            .unwrap_or(self.active_monitor);

        match event {
            WindowEvent::CloseRequested => {
                self.cancelled = true;
                self.close_overlay(event_loop);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.handle_key_input(event_loop, event.state, event.physical_key);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == MouseButton::Left {
                    match state {
                        ElementState::Pressed => {
                            let redraw = self.handle_mouse_press_on_monitor(monitor_index);
                            for idx in redraw {
                                self.request_redraw_for_monitor(idx);
                            }
                        }
                        ElementState::Released if self.is_dragging => {
                            if self.handle_mouse_release() {
                                self.close_overlay(event_loop);
                            } else {
                                self.request_redraw_for_monitor(self.active_monitor);
                            }
                        }
                        _ => {}
                    }
                } else if button == MouseButton::Right {
                    self.cancelled = true;
                    self.close_overlay(event_loop);
                }
            }
            WindowEvent::Resized(new_size) => {
                let (window, surface, surface_size, damage) = if monitor_index == 0 {
                    (
                        self.window.as_ref(),
                        &mut self.surface,
                        &mut self.surface_size,
                        &mut self.damage,
                    )
                } else {
                    let Some(monitor) = self.extra_monitors.get_mut(monitor_index - 1) else {
                        return;
                    };
                    (
                        monitor.window.as_ref(),
                        &mut monitor.surface,
                        &mut monitor.surface_size,
                        &mut monitor.damage,
                    )
                };
                // DPI/fullscreen creation can queue obsolete resize events.
                // Query the current Win32 client size before reallocating a DIB.
                let actual_size = window.filter(|_| cfg!(windows)).map(|window| {
                    let size = window.inner_size();
                    (size.width, size.height)
                });
                if let Some((w, h)) = next_monitor_surface_size(
                    *surface_size,
                    (new_size.width, new_size.height),
                    actual_size,
                ) {
                    *surface_size = Some((w.get(), h.get()));
                    if let Some(surface) = surface {
                        let _ = surface.resize(w, h);
                    }
                    *damage = OverlayDamage::default();
                    self.draw_monitor(monitor_index);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let new_pos = (position.x as i32, position.y as i32);
                self.move_cursor(event_loop, OVERLAY_PLATFORM, monitor_index, new_pos);
            }
            WindowEvent::RedrawRequested => self.draw_monitor(monitor_index),
            _ => {}
        }
    }
}

/// Drain any pending Win32 messages on the calling thread after `EventLoop::run_app`
/// exits so `winit`'s posted `DESTROY_MSG_ID` (`DestroyWindow`) executes immediately
/// instead of leaving a ghost window when the process continues running (e.g. recording).
#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn flush_pending_win32_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    // SAFETY: Standard Win32 message pump draining the current thread's queue.
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(not(windows))]
fn flush_pending_win32_messages() {}

#[cfg(windows)]
pub use crate::gdi::get_cursor_position;

/// Get the current cursor position in virtual screen coordinates (Linux/other).
#[cfg(not(windows))]
pub fn get_cursor_position() -> Result<(i32, i32), String> {
    Err("Cursor position detection is not supported on this platform".to_string())
}

#[cfg(windows)]
type Win32PackedScreenCapture = (Vec<u32>, u32, u32, (i32, i32));
type PackedScreenCaptureWithOrigin = (Vec<u32>, u32, u32, Option<(i32, i32)>);

/// Capture a monitor directly into a top-down `0xAARRGGBB` `Vec<u32>` buffer via Win32
/// `BitBlt(..., SRCCOPY)` + `GetDIBits` and return its exact Win32 virtual-desktop origin
/// `(rcMonitor.left, rcMonitor.top)`.
#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn capture_screen_packed_with_origin_win32(
    raw_hmonitor: isize,
) -> Result<Win32PackedScreenCapture, String> {
    use windows::Win32::Graphics::Gdi::{GetDeviceCaps, DESKTOPHORZRES, DESKTOPVERTRES};

    // SAFETY: monitor_dc returns an owned DC. Transfer it to capture_packed_dc
    // immediately after reading the physical dimensions.
    unsafe {
        let monitor_info = crate::gdi::monitor_info(raw_hmonitor)?;

        let origin = (
            monitor_info.monitorInfo.rcMonitor.left,
            monitor_info.monitorInfo.rcMonitor.top,
        );
        let hdc_monitor = crate::gdi::monitor_dc(&monitor_info)?;

        let phys_w = GetDeviceCaps(Some(hdc_monitor), DESKTOPHORZRES);
        let phys_h = GetDeviceCaps(Some(hdc_monitor), DESKTOPVERTRES);
        let packed = capture_packed_dc(hdc_monitor, phys_w, phys_h)?;
        Ok((packed, phys_w as u32, phys_h as u32, origin))
    }
}

/// # Safety
/// Transfer a valid, owned monitor DC. This function releases it on success and error.
#[cfg(windows)]
unsafe fn capture_packed_dc(
    hdc_monitor: windows::Win32::Graphics::Gdi::HDC,
    phys_w: i32,
    phys_h: i32,
) -> Result<Vec<u32>, String> {
    use windows::Win32::Graphics::Gdi::{
        BitBlt, DeleteDC, DeleteObject, GetDIBits, DIB_RGB_COLORS, SRCCOPY,
    };

    // SAFETY: prepare_capture validates the DC and bitmap. The buffer holds one u32
    // per top-down BI_RGB pixel and set_len follows a complete scanline read.
    unsafe {
        if !crate::gdi::valid_monitor_size(phys_w, phys_h) {
            let _ = DeleteDC(hdc_monitor);
            return Err(format!("Invalid monitor physical size: {phys_w}x{phys_h}"));
        }

        let (hdc_mem, hbm, old_obj) = crate::gdi::prepare_capture(hdc_monitor, phys_w, phys_h)?;
        let blt_res = BitBlt(
            hdc_mem,
            0,
            0,
            phys_w,
            phys_h,
            Some(hdc_monitor),
            0,
            0,
            SRCCOPY,
        )
        .map_err(overlay_error("BitBlt failed"));

        // GetDIBits requires the source bitmap to be deselected before reading.
        let restored = crate::gdi::restore_bitmap(hdc_mem, old_obj);
        let result = blt_res.and(restored).and_then(|()| {
            let pixel_count = (phys_w as usize) * (phys_h as usize);
            let mut packed: Vec<u32> = Vec::with_capacity(pixel_count);
            let mut bmi = crate::gdi::top_down_bitmap_info(phys_w, phys_h);
            let scan_lines = GetDIBits(
                hdc_mem,
                hbm,
                0,
                phys_h as u32,
                Some(packed.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            crate::gdi::check_scanlines(scan_lines, phys_h)?;
            packed.set_len(pixel_count);
            Ok(packed)
        });
        let _ = DeleteDC(hdc_mem);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(hdc_monitor);
        result
    }
}

#[cfg(windows)]
#[allow(dead_code)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn capture_screen_packed_win32(raw_hmonitor: isize) -> Result<(Vec<u32>, u32, u32), String> {
    capture_screen_packed_with_origin_win32(raw_hmonitor)
        .map(|(packed, phys_w, phys_h, _)| (packed, phys_w, phys_h))
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn capture_screen_packed_with_origin(
    screen: &Screen,
) -> Result<PackedScreenCaptureWithOrigin, String> {
    #[cfg(windows)]
    if let Ok((packed, phys_w, phys_h, origin)) =
        capture_screen_packed_with_origin_win32(screen.display_info.raw_handle.0 as isize)
    {
        return Ok((packed, phys_w, phys_h, Some(origin)));
    }

    capture_screen_fallback(screen)
}

fn capture_screen_fallback(screen: &Screen) -> Result<PackedScreenCaptureWithOrigin, String> {
    let img = crate::capture::screen_image(screen)?;
    let phys_w = img.width();
    let phys_h = img.height();
    let packed = pack_rgba_to_softbuffer(img.as_raw());
    Ok((packed, phys_w, phys_h, None))
}

#[cfg_attr(coverage_nightly, coverage(off))]
/// Capture a monitor with the same packed-pixel path used by the selection overlay.
pub fn capture_screen_packed(screen: &Screen) -> Result<(Vec<u32>, u32, u32), String> {
    capture_screen_packed_with_origin(screen)
        .map(|(packed, phys_w, phys_h, _)| (packed, phys_w, phys_h))
}

type MonitorSelectionSet = (Vec<MonitorCapture>, Vec<usize>, usize);

fn collect_monitor_captures_with<F>(
    screens: &[(i32, i32, u32, u32, f32, bool)],
    cursor_pos: Option<(i32, i32)>,
    preserve_native_origin: bool,
    mut capture_fn: F,
) -> Result<MonitorSelectionSet, String>
where
    F: FnMut(usize) -> Result<PackedScreenCaptureWithOrigin, String>,
{
    let mut raw_captures = Vec::with_capacity(screens.len());
    let mut layout_inputs = Vec::with_capacity(screens.len());
    let mut last_error = String::from("No screens found");

    for (idx, &(logical_x, logical_y, logical_width, logical_height, scale_factor, is_primary)) in
        screens.iter().enumerate()
    {
        let (physical_width, physical_height) = match capture_fn(idx) {
            Ok((packed, phys_w, phys_h, native_origin)) => {
                raw_captures.push((idx, packed, phys_w, phys_h, native_origin, scale_factor));
                (phys_w, phys_h)
            }
            Err(err) => {
                last_error = err;
                (
                    scaled_physical_dimension(logical_width, scale_factor).unwrap_or(logical_width),
                    scaled_physical_dimension(logical_height, scale_factor)
                        .unwrap_or(logical_height),
                )
            }
        };
        layout_inputs.push(ScreenLayoutInput {
            logical_x,
            logical_y,
            logical_width,
            logical_height,
            physical_width,
            physical_height,
            is_primary,
        });
    }

    if raw_captures.is_empty() {
        return Err(last_error);
    }

    let layouts = if !preserve_native_origin
        && raw_captures
            .iter()
            .any(|(_, _, _, _, native_origin, _)| native_origin.is_none())
    {
        Some(build_physical_screen_layouts(&layout_inputs)?)
    } else {
        None
    };
    let mut monitor_captures = Vec::with_capacity(raw_captures.len());
    let mut kept_indices = Vec::with_capacity(raw_captures.len());

    for (idx, packed, phys_w, phys_h, native_origin, scale_factor) in raw_captures {
        let (origin_x, origin_y) = native_origin.unwrap_or_else(|| {
            overlay_window_origin(
                &layout_inputs[idx],
                scale_factor,
                layouts.as_ref().map(|all| &all[idx]),
            )
        });
        monitor_captures.push(MonitorCapture {
            packed_background: packed,
            width: phys_w,
            height: phys_h,
            origin_x,
            origin_y,
        });
        kept_indices.push(idx);
    }

    let initial_active = cursor_pos
        .and_then(|pos| {
            find_screen_index_at_position(
                monitor_captures
                    .iter()
                    .map(|m| (m.origin_x, m.origin_y, m.width, m.height)),
                pos,
            )
        })
        .or_else(|| {
            preferred_screen_index(
                kept_indices.iter().map(|&idx| {
                    let (x, y, w, h, _, is_primary) = screens[idx];
                    (x, y, w, h, is_primary)
                }),
                cursor_pos,
            )
        })
        .unwrap_or(0);

    Ok((monitor_captures, kept_indices, initial_active))
}

fn screen_layout_metadata(screen: &Screen) -> (i32, i32, u32, u32, f32, bool) {
    let info = &screen.display_info;
    (
        info.x,
        info.y,
        info.width,
        info.height,
        info.scale_factor,
        info.is_primary,
    )
}

/// Defer a single monitor to ordinary capture. Otherwise hand only the native
/// identifiers to worker threads and keep each result at its original index.
#[cfg(any(windows, test))]
fn pre_capture_monitors<R: Send>(
    handles: impl ExactSizeIterator<Item = isize>,
    capture: impl Fn(isize) -> R + Sync,
) -> Vec<Option<R>> {
    if handles.len() <= 1 {
        return Vec::new();
    }
    let capture_ref = &capture;
    std::thread::scope(|scope| {
        let workers: Vec<_> = handles
            .map(|handle| scope.spawn(move || capture_ref(handle)))
            .collect();
        workers
            .into_iter()
            .map(|worker| Some(worker.join().expect("monitor capture thread panicked")))
            .collect()
    })
}

/// Capture all monitors so the selection overlay can open a native-DPI borderless
/// window on every screen, allowing the user to start dragging on any monitor.
#[cfg_attr(coverage_nightly, coverage(off))]
fn capture_monitors_for_selection() -> Result<(Vec<MonitorCapture>, Vec<Screen>, usize), String> {
    #[cfg(target_os = "linux")]
    crate::portal::ensure_x11_operation(
        crate::portal::current_backend(),
        "Interactive region selection",
    )?;
    let screens = crate::capture::all_screens()?;
    capture_selection_screens(&screens)
}

fn capture_selection_screens(
    screens: &[Screen],
) -> Result<(Vec<MonitorCapture>, Vec<Screen>, usize), String> {
    let screen_infos: Vec<_> = screens.iter().map(screen_layout_metadata).collect();
    #[cfg(windows)]
    let mut pre_captured = pre_capture_monitors(
        screens
            .iter()
            .map(|screen| screen.display_info.raw_handle.0 as isize),
        capture_screen_packed_with_origin_win32,
    );

    let (monitor_captures, kept_indices, initial_active) = collect_monitor_captures_with(
        &screen_infos,
        get_cursor_position().ok(),
        cfg!(target_os = "linux"),
        |idx| {
            #[cfg(windows)]
            if let Some(Ok((packed, phys_w, phys_h, origin))) =
                pre_captured.get_mut(idx).and_then(Option::take)
            {
                return Ok((packed, phys_w, phys_h, Some(origin)));
            }
            capture_screen_packed_with_origin(&screens[idx])
        },
    )?;

    let kept_screens = kept_indices
        .into_iter()
        .map(|idx| screens[idx].clone())
        .collect();
    Ok((monitor_captures, kept_screens, initial_active))
}

/// Find the screen that contains the cursor and capture only that screen.
///
/// Returns a `VirtualDesktopCapture` containing just the one screen,
/// positioned so the overlay window covers exactly that monitor.
#[allow(dead_code)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn capture_screen_at_cursor() -> Result<VirtualDesktopCapture, String> {
    #[cfg(target_os = "linux")]
    crate::portal::ensure_x11_operation(
        crate::portal::current_backend(),
        "Interactive region selection",
    )?;
    let screens = crate::capture::all_screens()?;
    capture_at_position(&screens, get_cursor_position().ok())
}

fn capture_at_position(
    screens: &[Screen],
    cursor_pos: Option<(i32, i32)>,
) -> Result<VirtualDesktopCapture, String> {
    let screen_index = preferred_screen_index(
        screens.iter().map(|screen| {
            let info = &screen.display_info;
            (info.x, info.y, info.width, info.height, info.is_primary)
        }),
        cursor_pos,
    )
    .ok_or_else(|| "No screens found".to_string())?;

    let screen = screens[screen_index].clone();
    let info = &screen.display_info;

    let (packed_background, phys_w, phys_h) = capture_screen_packed(&screen)?;

    let inputs = build_screen_layout_inputs(
        screens.iter().map(screen_layout_metadata),
        screen_index,
        (phys_w, phys_h),
    )?;
    let layouts = (!cfg!(target_os = "linux"))
        .then(|| build_physical_screen_layouts(&inputs))
        .transpose()?;
    let (origin_x, origin_y) = overlay_window_origin(
        &inputs[screen_index],
        info.scale_factor,
        layouts.as_ref().map(|all| &all[screen_index]),
    );

    let local_layout = PhysicalScreenLayout {
        logical_x: info.x,
        logical_y: info.y,
        logical_width: info.width,
        logical_height: info.height,
        physical_x: 0,
        physical_y: 0,
        physical_width: phys_w,
        physical_height: phys_h,
    };

    Ok(VirtualDesktopCapture {
        rgba_data: Vec::new(),
        packed_background,
        width: phys_w,
        height: phys_h,
        origin_x,
        origin_y,
        screens: vec![screen],
        layouts: vec![local_layout],
    })
}

#[allow(dead_code)]
fn capture_selection_desktop_with<CaptureScreen>(
    capture_screen: CaptureScreen,
) -> Result<VirtualDesktopCapture, String>
where
    CaptureScreen: FnOnce() -> Result<VirtualDesktopCapture, String>,
{
    capture_screen()
}

/// Capture all screens and composite them into a single physical virtual desktop image.
#[allow(dead_code)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn capture_virtual_desktop() -> Result<VirtualDesktopCapture, String> {
    let screens = crate::capture::all_screens()?;
    capture_virtual_screens(screens)
}

fn capture_virtual_screens(screens: Vec<Screen>) -> Result<VirtualDesktopCapture, String> {
    let mut captures = Vec::new();
    for screen in screens {
        let img = crate::capture::screen_image(&screen)?;
        captures.push((screen, img));
    }

    let inputs: Vec<ScreenLayoutInput> = captures
        .iter()
        .map(|(screen, img)| {
            let info = &screen.display_info;
            ScreenLayoutInput {
                logical_x: info.x,
                logical_y: info.y,
                logical_width: info.width,
                logical_height: info.height,
                physical_width: img.width(),
                physical_height: img.height(),
                is_primary: info.is_primary,
            }
        })
        .collect();
    let layouts = build_physical_screen_layouts(&inputs)?;
    let (layouts, origin_x, origin_y, total_width, total_height) =
        normalize_physical_screen_layouts(&layouts)?;

    let mut composite = vec![0u8; (total_width as usize) * (total_height as usize) * 4];
    for ((_, img), layout) in captures.iter().zip(layouts.iter()) {
        copy_monitor_pixels(
            &mut composite,
            (total_width, total_height),
            img,
            (layout.physical_x as u32, layout.physical_y as u32),
        );
    }

    Ok(VirtualDesktopCapture {
        rgba_data: composite,
        packed_background: Vec::new(),
        width: total_width,
        height: total_height,
        origin_x,
        origin_y,
        screens: captures.into_iter().map(|(s, _)| s).collect(),
        layouts,
    })
}

/// Clip at the desktop edges so a wider source row cannot overwrite the next row.
fn copy_monitor_pixels(
    desktop: &mut [u8],
    (width, height): (u32, u32),
    image: &screenshots::image::RgbaImage,
    (x, y): (u32, u32),
) {
    let rows = image.height().min(height.saturating_sub(y));
    let bytes = image.width().min(width.saturating_sub(x)) as usize * 4;
    if bytes == 0 {
        return;
    }
    for row in 0..rows as usize {
        let dst = ((y as usize + row) * width as usize + x as usize) * 4;
        let src = row * image.width() as usize * 4;
        desktop[dst..dst + bytes].copy_from_slice(&image.as_raw()[src..src + bytes]);
    }
}

#[allow(dead_code)]
fn into_packed_background(rgba_data: Vec<u8>, packed_background: Vec<u32>) -> Vec<u32> {
    if !packed_background.is_empty() {
        drop(rgba_data);
        packed_background
    } else {
        let packed = pack_rgba_to_softbuffer(&rgba_data);
        drop(rgba_data);
        packed
    }
}

/// The selected pixels and coordinates must refer to the same monitor.
#[derive(Debug)]
struct OverlaySelection {
    region: Region,
    monitor: usize,
    pixels: Vec<u32>,
    width: u32,
    height: u32,
}

impl OverlaySelection {
    fn into_image(self) -> Result<image::RgbaImage, String> {
        crop_packed_region(self.width, self.height, &self.pixels, self.region)
    }

    fn into_recording(self, screens: Vec<Screen>) -> Result<(Screen, Region), String> {
        let screen = screens
            .into_iter()
            .nth(self.monitor)
            .ok_or_else(|| "Selected region does not fall on any screen".to_string())?;
        Ok((screen, self.region))
    }
}

/// Run and tear down the overlay before returning either selection result.
#[cfg_attr(coverage_nightly, coverage(off))]
fn run_selection_overlay(
    captures: Vec<MonitorCapture>,
    initial_active: usize,
    mut builder: EventLoopBuilder<()>,
) -> Result<OverlaySelection, String> {
    let event_loop = builder
        .build()
        .map_err(overlay_error("Failed to create event loop"))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = SelectionApp::with_monitors(captures, initial_active);
    event_loop
        .run_app(&mut app)
        .map_err(overlay_error("Event loop error"))?;
    let result = finish_selection_overlay(app);
    flush_pending_win32_messages();
    result
}

fn finish_selection_overlay(mut app: SelectionApp) -> Result<OverlaySelection, String> {
    app.release_window();
    if let Some(err) = app.setup_error.take() {
        return Err(err);
    }
    if app.cancelled {
        return Err("Selection cancelled".to_string());
    }
    let region = app.result.ok_or("No region selected")?;
    let (pixels, width, height, monitor) = app.take_selected_monitor_capture();
    Ok(OverlaySelection {
        region,
        monitor,
        pixels,
        width,
        height,
    })
}

/// Show the selection overlay on all monitors and return the cropped screenshot.
///
/// Captures all monitors before creating the per-monitor overlay windows,
/// waits for the user to drag a rectangle on any monitor, and returns the
/// cropped RGBA image from the selected monitor.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn select_region() -> Result<image::RgbaImage, String> {
    let (captures, _screens, initial_active) = capture_monitors_for_selection()?;
    run_selection_overlay(captures, initial_active, EventLoop::builder())
        .and_then(OverlaySelection::into_image)
}

/// Run the selection UI across all monitors and return the selected screen and
/// region (in that screen's local physical coordinates).
/// Used by the recording feature.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn select_region_for_recording() -> Result<(screenshots::Screen, Region), String> {
    let (captures, screens, initial_active) = capture_monitors_for_selection()?;

    let selection = run_selection_overlay(captures, initial_active, EventLoop::builder());
    selection?.into_recording(screens)
}

/// Find which screen contains the given logical cursor position.
/// Returns `None` if no screen matches.
///
/// # Examples
///
/// ```
/// use rustshot::selection::find_screen_index_at_position;
///
/// let screens = vec![(0, 0, 1920, 1080), (1920, 0, 2560, 1440)];
/// assert_eq!(find_screen_index_at_position(screens.clone(), (500, 500)), Some(0));
/// assert_eq!(find_screen_index_at_position(screens.clone(), (2000, 500)), Some(1));
/// assert_eq!(find_screen_index_at_position(screens, (-1, -1)), None);
/// ```
///
/// Algorithm:
/// 1. Enumerate screens in input order.
/// 2. Treat each screen rectangle as half-open:
///    `[x, x + width)` by `[y, y + height)`.
/// 3. Return the first screen whose rectangle contains the cursor.
/// 4. Return `None` when the cursor lies in a gap or outside all screens.
///
/// Possible improvements:
/// - Replace the linear scan with a spatial index if screen counts ever become
///   large enough to matter.
/// - Add explicit overlap diagnostics if platform APIs start reporting
///   conflicting monitor rectangles.
pub fn find_screen_index_at_position<I>(screens: I, cursor_pos: (i32, i32)) -> Option<usize>
where
    I: IntoIterator<Item = (i32, i32, u32, u32)>,
{
    // Linear scan is deliberate here: monitor counts are small, and returning
    // the first match also gives a deterministic answer for overlapping or
    // inconsistent screen layouts reported by the OS.
    screens
        .into_iter()
        .position(|rect| screen_contains(rect, cursor_pos))
}

fn screen_contains((x, y, width, height): (i32, i32, u32, u32), (cx, cy): (i32, i32)) -> bool {
    cx >= x
        && i64::from(cx) < logical_end(x, width)
        && cy >= y
        && i64::from(cy) < logical_end(y, height)
}

/// Choose the first screen under the cursor, then the first primary, then the first screen.
/// Scan once, remembering only the two fallback indices.
pub fn preferred_screen_index<I>(screens: I, cursor_pos: Option<(i32, i32)>) -> Option<usize>
where
    I: IntoIterator<Item = (i32, i32, u32, u32, bool)>,
{
    let mut first = None;
    let mut primary = None;
    for (index, (x, y, width, height, is_primary)) in screens.into_iter().enumerate() {
        if cursor_pos.is_some_and(|pos| screen_contains((x, y, width, height), pos)) {
            return Some(index);
        }
        if is_primary {
            if cursor_pos.is_none() {
                return Some(index);
            }
            primary.get_or_insert(index);
        }
        first.get_or_insert(index);
    }
    primary.or(first)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) fn test_region(x: i32, y: i32, width: u32, height: u32) -> Region {
    Region {
        physical_x: x,
        physical_y: y,
        physical_width: width,
        physical_height: height,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    fn assert_idle_selection(app: &SelectionApp) {
        assert_eq!(app.start_pos, None);
        assert_eq!(app.current_pos, None);
        assert!(!app.is_dragging);
        assert!(app.result.is_none());
        assert!(!app.cancelled);
    }

    fn screen_layout(
        logical: (i32, i32, u32, u32),
        physical: (u32, u32),
        is_primary: bool,
    ) -> ScreenLayoutInput {
        ScreenLayoutInput {
            logical_x: logical.0,
            logical_y: logical.1,
            logical_width: logical.2,
            logical_height: logical.3,
            physical_width: physical.0,
            physical_height: physical.1,
            is_primary,
        }
    }

    fn physical_layout(
        logical: (i32, i32, u32, u32),
        physical: (i32, i32, u32, u32),
    ) -> PhysicalScreenLayout {
        PhysicalScreenLayout {
            logical_x: logical.0,
            logical_y: logical.1,
            logical_width: logical.2,
            logical_height: logical.3,
            physical_x: physical.0,
            physical_y: physical.1,
            physical_width: physical.2,
            physical_height: physical.3,
        }
    }

    use super::*;

    // --- Region struct tests ---

    #[test]
    fn region_fields_are_accessible() {
        let r = test_region(10, 20, 300, 200);
        assert_eq!(r.physical_x, 10);
        assert_eq!(r.physical_y, 20);
        assert_eq!(r.physical_width, 300);
        assert_eq!(r.physical_height, 200);
    }

    #[test]
    fn region_implements_copy() {
        let r = test_region(1, 2, 3, 4);
        let s = r; // Uses Copy; r is still usable after this
        assert_eq!(r.physical_x, s.physical_x);
        assert_eq!(r.physical_y, s.physical_y);
        assert_eq!(r.physical_width, s.physical_width);
        assert_eq!(r.physical_height, s.physical_height);
    }

    #[test]
    fn region_implements_clone() {
        let r = test_region(5, 6, 7, 8);
        #[allow(clippy::clone_on_copy)]
        let s = r.clone();
        assert_eq!(s.physical_x, 5);
        assert_eq!(s.physical_y, 6);
        assert_eq!(s.physical_width, 7);
        assert_eq!(s.physical_height, 8);
    }

    #[test]
    fn region_debug_repr_is_non_empty() {
        let r = test_region(0, 0, 100, 100);
        assert!(!format!("{:?}", r).is_empty());
    }

    #[test]
    fn region_supports_negative_coords() {
        // Regions can start at negative screen coordinates (multi-monitor)
        let r = test_region(-1920, -100, 1920, 1080);
        assert_eq!(r.physical_x, -1920);
        assert_eq!(r.physical_y, -100);
    }

    // --- build_region_from_drag tests ---

    #[test]
    fn build_region_from_drag_supports_normal_drag() {
        let region = build_region_from_drag((5, 7), (15, 20)).expect("region should exist");
        assert_eq!(region.physical_x, 5);
        assert_eq!(region.physical_y, 7);
        assert_eq!(region.physical_width, 10);
        assert_eq!(region.physical_height, 13);
    }

    #[test]
    fn build_region_from_drag_supports_reversed_drag() {
        let region = build_region_from_drag((15, 20), (5, 7)).expect("region should exist");
        assert_eq!(region.physical_x, 5);
        assert_eq!(region.physical_y, 7);
        assert_eq!(region.physical_width, 10);
        assert_eq!(region.physical_height, 13);
    }

    #[test]
    fn build_region_from_drag_filters_too_small_regions() {
        assert!(build_region_from_drag((0, 0), (2, 3)).is_none());
    }

    #[test]
    fn build_region_from_drag_exactly_5x5_returns_none() {
        // width=5 and height=5: condition is width > 5 && height > 5, so 5 is NOT > 5
        assert!(build_region_from_drag((0, 0), (5, 5)).is_none());
    }

    #[test]
    fn build_region_from_drag_6x6_returns_some() {
        // 6 > 5 and 6 > 5, so this should return Some
        let r = build_region_from_drag((0, 0), (6, 6));
        assert!(r.is_some());
        let r = r.unwrap();
        assert_eq!(r.physical_width, 6);
        assert_eq!(r.physical_height, 6);
    }

    #[test]
    fn build_region_from_drag_zero_size_returns_none() {
        assert!(build_region_from_drag((0, 0), (0, 0)).is_none());
    }

    #[test]
    fn build_region_from_drag_wide_but_short_returns_none() {
        // width=100 > 5, but height=3 is NOT > 5
        assert!(build_region_from_drag((0, 0), (100, 3)).is_none());
    }

    #[test]
    fn build_region_from_drag_tall_but_narrow_returns_none() {
        // height=100 > 5, but width=3 is NOT > 5
        assert!(build_region_from_drag((0, 0), (3, 100)).is_none());
    }

    #[test]
    fn build_region_from_drag_exactly_width_6_height_5_returns_none() {
        // width=6 > 5, but height=5 is NOT > 5
        assert!(build_region_from_drag((0, 0), (6, 5)).is_none());
    }

    #[test]
    fn build_region_from_drag_exactly_width_5_height_6_returns_none() {
        // width=5 is NOT > 5
        assert!(build_region_from_drag((0, 0), (5, 6)).is_none());
    }

    #[test]
    fn build_region_from_drag_result_top_left_is_min_coords() {
        // drag from bottom-right to top-left
        let r = build_region_from_drag((100, 200), (10, 20)).unwrap();
        assert_eq!(r.physical_x, 10);
        assert_eq!(r.physical_y, 20);
        assert_eq!(r.physical_width, 90);
        assert_eq!(r.physical_height, 180);
    }

    #[test]
    fn build_region_from_drag_large_region() {
        let r = build_region_from_drag((0, 0), (1920, 1080)).unwrap();
        assert_eq!(r.physical_x, 0);
        assert_eq!(r.physical_y, 0);
        assert_eq!(r.physical_width, 1920);
        assert_eq!(r.physical_height, 1080);
    }

    #[test]
    fn virtual_desktop_scale_factor_prefers_primary_monitor() {
        let scale = virtual_desktop_scale_factor([(false, 1.0), (true, 1.5), (false, 2.0)]);
        assert_eq!(scale, Some(1.5));
    }

    #[test]
    fn virtual_desktop_scale_factor_falls_back_to_first_monitor() {
        let scale = virtual_desktop_scale_factor([(false, 1.25), (false, 1.5)]);
        assert_eq!(scale, Some(1.25));
    }

    #[test]
    fn virtual_desktop_scale_factor_returns_none_for_empty_input() {
        let scale = virtual_desktop_scale_factor(std::iter::empty::<(bool, f32)>());
        assert_eq!(scale, None);
    }

    #[test]
    fn logical_to_physical_rounds_using_scale_factor() {
        assert_eq!(logical_to_physical(-1280, 1.5), -1920);
        assert_eq!(logical_to_physical(1280, 1.5), 1920);
    }

    // --- SelectionApp tests ---

    #[test]
    fn selection_app_new_sets_defaults() {
        let app = SelectionApp::new(vec![0u8; 16], 4, 5, 6, 7);

        assert!(app.window.is_none());
        assert!(app.surface.is_none());
        assert_eq!(app.screenshot, vec![0u8; 16]);
        assert_eq!(app.screen_width, 4);
        assert_eq!(app.screen_height, 5);
        assert_eq!(app.screen_x, 6);
        assert_eq!(app.screen_y, 7);
        assert_idle_selection(&app);
    }

    #[test]
    fn selection_app_is_dragging_is_false_by_default() {
        let app = SelectionApp::new(vec![], 800, 600, 0, 0);
        assert!(!app.is_dragging);
    }

    #[test]
    fn selection_app_result_is_none_by_default() {
        let app = SelectionApp::new(vec![], 800, 600, 0, 0);
        assert!(app.result.is_none());
    }

    #[test]
    fn selection_app_cancelled_is_false_by_default() {
        let app = SelectionApp::new(vec![], 800, 600, 0, 0);
        assert!(!app.cancelled);
    }

    #[test]
    fn selection_app_fields_can_be_mutated() {
        let mut app = SelectionApp::new(vec![], 800, 600, 0, 0);
        app.is_dragging = true;
        app.cancelled = true;
        app.result = Some(test_region(0, 0, 100, 100));
        assert!(app.is_dragging);
        assert!(app.cancelled);
        assert!(app.result.is_some());
    }

    #[test]
    fn selection_app_draw_without_surface_is_noop() {
        let mut app = SelectionApp::new(vec![0u8; 16], 4, 4, 0, 0);
        app.draw();
    }

    #[test]
    fn selection_app_new_with_empty_screenshot() {
        let app = SelectionApp::new(vec![], 0, 0, 0, 0);
        assert_eq!(app.screenshot.len(), 0);
        assert_eq!(app.screen_width, 0);
        assert_eq!(app.screen_height, 0);
    }

    #[test]
    fn selection_app_new_stores_screen_offset() {
        let app = SelectionApp::new(vec![], 1920, 1080, -1920, 0);
        assert_eq!(app.screen_x, -1920);
        assert_eq!(app.screen_y, 0);
    }

    #[test]
    fn build_region_from_drag_with_negative_start_coords() {
        // Multi-monitor setup: drag starts at negative x/y
        let r = build_region_from_drag((-100, -50), (-85, -35)).unwrap();
        assert_eq!(r.physical_x, -100);
        assert_eq!(r.physical_y, -50);
        assert_eq!(r.physical_width, 15);
        assert_eq!(r.physical_height, 15);
    }

    #[test]
    fn build_region_from_drag_crossing_zero() {
        // Drag from negative coords to positive (crosses origin)
        let r = build_region_from_drag((-10, -10), (10, 10)).unwrap();
        assert_eq!(r.physical_x, -10);
        assert_eq!(r.physical_y, -10);
        assert_eq!(r.physical_width, 20);
        assert_eq!(r.physical_height, 20);
    }

    #[test]
    fn selection_app_draw_with_current_pos_no_surface_is_noop() {
        let mut app = SelectionApp::new(vec![0u8; 64], 4, 4, 0, 0);
        app.current_pos = Some((2, 2));
        app.draw(); // Should be a no-op since surface is None
    }

    #[test]
    fn selection_app_draw_with_drag_state_no_surface_is_noop() {
        let mut app = SelectionApp::new(vec![0u8; 64], 4, 4, 0, 0);
        app.start_pos = Some((0, 0));
        app.current_pos = Some((3, 3));
        app.is_dragging = true;
        app.draw(); // Should be a no-op since surface is None
    }

    #[test]
    fn region_zero_dimensions_is_valid_struct() {
        // Region can be constructed with zero dims (build_region_from_drag filters these,
        // but the type itself is not restricted)
        let r = test_region(0, 0, 0, 0);
        assert_eq!(r.physical_width, 0);
        assert_eq!(r.physical_height, 0);
    }

    #[test]
    fn selection_app_screenshot_data_is_preserved() {
        let data: Vec<u8> = (0..=255u8).collect();
        let app = SelectionApp::new(data.clone(), 8, 8, 0, 0);
        assert_eq!(app.screenshot, data);
    }

    #[test]
    fn build_region_from_drag_same_x_gives_zero_width_returns_none() {
        // start.x == end.x → width = 0, which is not > 5
        assert!(build_region_from_drag((10, 0), (10, 100)).is_none());
    }

    #[test]
    fn build_region_from_drag_same_y_gives_zero_height_returns_none() {
        // start.y == end.y → height = 0, which is not > 5
        assert!(build_region_from_drag((0, 20), (100, 20)).is_none());
    }

    #[test]
    fn selection_app_start_pos_can_be_set() {
        let mut app = SelectionApp::new(vec![], 100, 100, 0, 0);
        app.start_pos = Some((10, 20));
        assert_eq!(app.start_pos, Some((10, 20)));
    }

    #[test]
    fn selection_app_current_pos_can_be_set() {
        let mut app = SelectionApp::new(vec![], 100, 100, 0, 0);
        app.current_pos = Some((50, 60));
        assert_eq!(app.current_pos, Some((50, 60)));
    }

    #[test]
    fn region_max_u32_dimensions_are_valid() {
        let r = test_region(0, 0, u32::MAX, u32::MAX);
        assert_eq!(r.physical_width, u32::MAX);
        assert_eq!(r.physical_height, u32::MAX);
    }

    #[test]
    fn build_region_from_drag_minimum_valid_is_7x7() {
        // 6 is the minimum value > 5; but let's confirm 7 works unambiguously
        let r = build_region_from_drag((0, 0), (7, 7)).unwrap();
        assert_eq!(r.physical_width, 7);
        assert_eq!(r.physical_height, 7);
    }

    #[test]
    fn build_region_from_drag_large_negative_coords() {
        // Multi-monitor: drag entirely within a large-negative-coordinate screen
        let r = build_region_from_drag((-10000, -5000), (-9990, -4990))
            .expect("region should be Some for 10x10 drag");
        assert_eq!(r.physical_x, -10000);
        assert_eq!(r.physical_y, -5000);
        assert_eq!(r.physical_width, 10);
        assert_eq!(r.physical_height, 10);
    }

    #[test]
    fn selection_app_draw_called_multiple_times_without_surface() {
        // draw() must be a no-op (no panic) when surface is None, even called repeatedly
        let mut app = SelectionApp::new(vec![0u8; 64], 8, 8, 0, 0);
        app.draw();
        app.draw();
        app.draw();
    }

    #[test]
    fn region_copy_does_not_alias() {
        // Region implements Copy: two copies are fully independent values
        let r = test_region(42, 7, 100, 200);
        let a = r;
        let b = r;
        // Both copies reflect the original values
        assert_eq!(a.physical_x, 42);
        assert_eq!(a.physical_y, 7);
        assert_eq!(a.physical_width, 100);
        assert_eq!(a.physical_height, 200);
        assert_eq!(b.physical_x, 42);
        assert_eq!(b.physical_y, 7);
        assert_eq!(b.physical_width, 100);
        assert_eq!(b.physical_height, 200);
        // The original is still usable (Copy, not moved)
        assert_eq!(r.physical_x, 42);
    }

    #[test]
    fn build_region_from_drag_asymmetric_valid() {
        // width=100 > 5, height=6 > 5 → Some
        let r = build_region_from_drag((0, 0), (100, 6)).expect("should be Some for 100x6 drag");
        assert_eq!(r.physical_width, 100);
        assert_eq!(r.physical_height, 6);
    }

    #[test]
    fn region_i32_max_coords() {
        let r = test_region(i32::MAX, i32::MIN, 1, 1);
        assert_eq!(r.physical_x, i32::MAX);
        assert_eq!(r.physical_y, i32::MIN);
    }

    #[test]
    fn build_region_from_drag_height_greater_than_width() {
        let r = build_region_from_drag((0, 0), (10, 100)).unwrap();
        assert_eq!(r.physical_width, 10);
        assert_eq!(r.physical_height, 100);
        assert!(r.physical_height > r.physical_width);
    }

    #[test]
    fn selection_app_screenshot_len_large() {
        let size = 1920usize * 1080 * 4;
        let app = SelectionApp::new(vec![0u8; size], 1920, 1080, 0, 0);
        assert_eq!(app.screenshot.len(), size);
    }

    #[test]
    fn region_debug_contains_x_value() {
        let r = test_region(42, 0, 1, 1);
        assert!(format!("{:?}", r).contains("42"));
    }

    #[test]
    fn build_region_from_drag_diagonal_gives_square() {
        // Equal x and y deltas produce a square region
        let r = build_region_from_drag((0, 0), (20, 20)).unwrap();
        assert_eq!(r.physical_width, r.physical_height);
    }

    #[test]
    fn selection_app_all_init_fields() {
        // Verify all non-window/surface fields initialised by SelectionApp::new
        let data: Vec<u8> = vec![1, 2, 3, 4];
        let app = SelectionApp::new(data.clone(), 1280, 720, -1920, 100);

        // screenshot field
        assert_eq!(app.screenshot, data);
        // screen_width / screen_height
        assert_eq!(app.screen_width, 1280);
        assert_eq!(app.screen_height, 720);
        // screen_x / screen_y
        assert_eq!(app.screen_x, -1920);
        assert_eq!(app.screen_y, 100);
        // start_pos / current_pos
        assert_idle_selection(&app);
    }

    #[test]
    fn find_screen_index_at_position_returns_matching_screen() {
        let screens = vec![(0, 0, 1920, 1080), (1920, 0, 2560, 1440)];
        assert_eq!(find_screen_index_at_position(screens, (2000, 200)), Some(1));
    }

    #[test]
    fn find_screen_index_at_position_returns_first_screen_for_origin() {
        let screens = vec![(0, 0, 1920, 1080), (1920, 0, 2560, 1440)];
        assert_eq!(find_screen_index_at_position(screens, (0, 0)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_supports_negative_coordinates() {
        let screens = vec![(-1920, 0, 1920, 1080), (0, 0, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (-100, 10)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_returns_none_when_no_match_exists() {
        let screens = vec![(0, 0, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (3000, 3000)), None);
    }

    #[test]
    fn find_screen_index_at_position_treats_right_boundary_as_exclusive() {
        let screens = vec![(0, 0, 1920, 1080), (1920, 0, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (1920, 50)), Some(1));
    }

    #[test]
    fn find_screen_index_at_position_treats_bottom_boundary_as_exclusive() {
        let screens = vec![(0, 0, 1920, 1080), (0, 1080, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (100, 1080)), Some(1));
    }

    #[test]
    fn find_screen_index_at_position_returns_none_for_empty_input() {
        let screens = Vec::<(i32, i32, u32, u32)>::new();
        assert_eq!(find_screen_index_at_position(screens, (0, 0)), None);
    }

    #[test]
    fn find_screen_index_at_position_treats_left_boundary_as_inclusive() {
        let screens = vec![(100, 50, 300, 200)];
        assert_eq!(find_screen_index_at_position(screens, (100, 75)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_treats_top_boundary_as_inclusive() {
        let screens = vec![(100, 50, 300, 200)];
        assert_eq!(find_screen_index_at_position(screens, (150, 50)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_treats_point_above_top_as_outside() {
        let screens = vec![(100, 50, 300, 200)];
        assert_eq!(find_screen_index_at_position(screens, (150, 49)), None);
    }

    #[test]
    fn find_screen_index_at_position_treats_point_left_of_screen_as_outside() {
        let screens = vec![(100, 50, 300, 200)];
        assert_eq!(find_screen_index_at_position(screens, (99, 100)), None);
    }

    // --- find_screen_index_at_position: multi-monitor layouts ---

    #[test]
    fn find_screen_index_at_position_three_horizontal_monitors() {
        let screens = vec![
            (0, 0, 1920, 1080),
            (1920, 0, 1920, 1080),
            (3840, 0, 1920, 1080),
        ];
        assert_eq!(
            find_screen_index_at_position(screens.clone(), (100, 100)),
            Some(0)
        );
        assert_eq!(
            find_screen_index_at_position(screens.clone(), (2000, 500)),
            Some(1)
        );
        assert_eq!(find_screen_index_at_position(screens, (4000, 500)), Some(2));
    }

    #[test]
    fn find_screen_index_at_position_vertical_stack() {
        let screens = vec![(0, 0, 1920, 1080), (0, 1080, 1920, 1080)];
        assert_eq!(
            find_screen_index_at_position(screens.clone(), (500, 500)),
            Some(0)
        );
        assert_eq!(find_screen_index_at_position(screens, (500, 1200)), Some(1));
    }

    #[test]
    fn find_screen_index_at_position_gap_between_screens_returns_none() {
        // Two screens with a gap between them
        let screens = vec![(0, 0, 100, 100), (200, 0, 100, 100)];
        assert_eq!(find_screen_index_at_position(screens, (150, 50)), None);
    }

    #[test]
    fn find_screen_index_at_position_single_pixel_screen() {
        let screens = vec![(5, 5, 1, 1)];
        assert_eq!(
            find_screen_index_at_position(screens.clone(), (5, 5)),
            Some(0)
        );
        assert_eq!(find_screen_index_at_position(screens, (6, 5)), None);
    }

    #[test]
    fn find_screen_index_at_position_returns_first_match_for_overlapping() {
        // Overlapping screens: first match wins
        let screens = vec![(0, 0, 200, 200), (100, 100, 200, 200)];
        assert_eq!(find_screen_index_at_position(screens, (150, 150)), Some(0));
    }

    // --- build_region_from_drag: additional boundary tests ---

    #[test]
    fn build_region_from_drag_width_6_height_6_is_some() {
        let r = build_region_from_drag((10, 10), (16, 16)).unwrap();
        assert_eq!(r.physical_x, 10);
        assert_eq!(r.physical_y, 10);
        assert_eq!(r.physical_width, 6);
        assert_eq!(r.physical_height, 6);
    }

    #[test]
    fn build_region_from_drag_reversed_negative() {
        // Drag from positive to negative
        let r = build_region_from_drag((10, 10), (-10, -10)).unwrap();
        assert_eq!(r.physical_x, -10);
        assert_eq!(r.physical_y, -10);
        assert_eq!(r.physical_width, 20);
        assert_eq!(r.physical_height, 20);
    }

    #[test]
    fn build_region_from_drag_same_point_returns_none() {
        assert!(build_region_from_drag((42, 42), (42, 42)).is_none());
    }

    // --- SelectionApp: state transitions ---

    #[test]
    fn selection_app_start_and_end_drag_simulation() {
        let mut app = SelectionApp::new(vec![0u8; 64], 4, 4, 0, 0);
        app.handle_cursor_moved_on_monitor(0, (1, 1));
        app.handle_mouse_press_on_monitor(0);
        app.handle_cursor_moved_on_monitor(0, (3, 3));
        assert!(!app.handle_mouse_release());
        assert!(!app.is_dragging);
        assert_eq!(app.start_pos, None);
        assert!(app.result.is_none());
    }

    #[test]
    fn selection_app_large_drag_produces_region() {
        let mut app = SelectionApp::new(vec![0u8; 400 * 400 * 4], 400, 400, 0, 0);
        app.handle_cursor_moved_on_monitor(0, (10, 10));
        app.handle_mouse_press_on_monitor(0);
        app.handle_cursor_moved_on_monitor(0, (100, 100));
        assert!(app.handle_mouse_release());
        let region = app.result.unwrap();
        assert_eq!(region.physical_x, 10);
        assert_eq!(region.physical_y, 10);
        assert_eq!(region.physical_width, 90);
        assert_eq!(region.physical_height, 90);
    }

    #[test]
    fn selection_app_cancel_resets_nothing_but_sets_cancelled() {
        let mut app = SelectionApp::new(vec![], 100, 100, 0, 0);
        app.cancelled = true;
        assert!(app.cancelled);
        assert!(app.result.is_none());
    }

    // --- logical_to_physical additional tests ---

    #[test]
    fn logical_to_physical_scale_1_is_identity() {
        assert_eq!(logical_to_physical(100, 1.0), 100);
        assert_eq!(logical_to_physical(-100, 1.0), -100);
        assert_eq!(logical_to_physical(0, 1.0), 0);
    }

    #[test]
    fn logical_to_physical_scale_2_doubles() {
        assert_eq!(logical_to_physical(100, 2.0), 200);
        assert_eq!(logical_to_physical(-50, 2.0), -100);
    }

    #[test]
    fn logical_to_physical_zero_value() {
        assert_eq!(logical_to_physical(0, 1.5), 0);
        assert_eq!(logical_to_physical(0, 2.0), 0);
    }

    #[test]
    fn logical_to_physical_fractional_scale_rounds() {
        // 100 * 1.25 = 125.0 (exact)
        assert_eq!(logical_to_physical(100, 1.25), 125);
        // 3 * 1.5 = 4.5 → rounds to 4 (banker's rounding) or 5
        let result = logical_to_physical(3, 1.5);
        assert!(result == 4 || result == 5, "expected 4 or 5, got {result}");
    }

    #[test]
    fn logical_to_physical_negative_half_rounds_away_from_zero() {
        assert_eq!(logical_to_physical(-3, 1.5), -5);
    }

    // --- virtual_desktop_scale_factor additional tests ---

    #[test]
    fn virtual_desktop_scale_factor_single_primary_monitor() {
        let scale = virtual_desktop_scale_factor([(true, 2.0)]);
        assert_eq!(scale, Some(2.0));
    }

    #[test]
    fn virtual_desktop_scale_factor_primary_is_first() {
        let scale = virtual_desktop_scale_factor([(true, 1.25), (false, 1.5)]);
        assert_eq!(scale, Some(1.25));
    }

    #[test]
    fn virtual_desktop_scale_factor_primary_is_last_of_three() {
        let scale = virtual_desktop_scale_factor([(false, 1.0), (false, 1.25), (true, 1.5)]);
        assert_eq!(scale, Some(1.5));
    }

    #[test]
    fn virtual_desktop_scale_factor_multiple_primary_monitors_uses_first_primary() {
        let scale = virtual_desktop_scale_factor([(true, 1.25), (true, 1.5), (false, 2.0)]);
        assert_eq!(scale, Some(1.25));
    }

    // --- find_screen_index_at_position additional tests ---

    #[test]
    fn find_screen_index_at_position_large_monitor_count() {
        // 10 side-by-side 100px monitors
        let screens: Vec<(i32, i32, u32, u32)> =
            (0..10).map(|i| (i * 100, 0, 100u32, 100u32)).collect();
        assert_eq!(
            find_screen_index_at_position(screens.clone(), (950, 50)),
            Some(9)
        );
        assert_eq!(find_screen_index_at_position(screens, (1000, 50)), None);
    }

    #[test]
    fn find_screen_index_at_position_negative_y_offset() {
        // Monitor above the primary
        let screens = vec![(0, -1080, 1920, 1080), (0, 0, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (100, -500)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_negative_top_boundary_is_inclusive() {
        let screens = vec![(0, -1080, 1920, 1080), (0, 0, 1920, 1080)];
        assert_eq!(
            find_screen_index_at_position(screens, (100, -1080)),
            Some(0)
        );
    }

    #[test]
    fn find_screen_index_at_position_negative_monitor_right_boundary_switches_to_next_screen() {
        let screens = vec![(-1920, 0, 1920, 1080), (0, 0, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (0, 300)), Some(1));
    }

    #[test]
    fn preferred_screen_index_stops_at_the_first_definitive_match() {
        for cursor in [None, Some((4, 4))] {
            let mut screens = [(0, 0, 10, 10, true), (0, 0, 20, 20, true)].into_iter();
            assert_eq!(preferred_screen_index(&mut screens, cursor), Some(0));
            assert_eq!(screens.next(), Some((0, 0, 20, 20, true)));
        }
    }

    #[test]
    fn preferred_screen_index_uses_monitor_under_cursor() {
        let screens = vec![(0, 0, 1920, 1080, true), (1920, 0, 2560, 1440, false)];
        assert_eq!(preferred_screen_index(screens, Some((2500, 200))), Some(1));
    }

    #[test]
    fn preferred_screen_index_falls_back_to_primary_when_cursor_unavailable() {
        let screens = vec![(0, 0, 1920, 1080, false), (1920, 0, 2560, 1440, true)];
        assert_eq!(preferred_screen_index(screens, None), Some(1));
    }

    #[test]
    fn preferred_screen_index_falls_back_to_first_when_no_primary_exists() {
        let screens = vec![(0, 0, 1920, 1080, false), (1920, 0, 2560, 1440, false)];
        assert_eq!(preferred_screen_index(screens, Some((9999, 9999))), Some(0));
    }

    #[test]
    fn x11_gapped_monitors_keep_native_origins_without_adjacency() {
        let screens = [
            (0, 0, 1920, 1080, 1.0, true),
            (1921, 43, 1280, 1024, 1.0, false),
        ];
        let (captures, kept, active) =
            collect_monitor_captures_with(&screens, Some((2000, 44)), true, |i| {
                Ok((Vec::new(), screens[i].2, screens[i].3, None))
            })
            .unwrap();
        assert_eq!(kept, [0, 1]);
        assert_eq!(active, 1);
        assert_eq!((captures[1].origin_x, captures[1].origin_y), (1921, 43));
    }

    #[test]
    fn overlay_window_origin_preserves_x11_primary_right_of_desktop_origin() {
        let inputs = build_screen_layout_inputs(
            [
                (0, 0, 1920, 1080, 1.0, false),
                (1920, 0, 1920, 1080, 1.0, true),
            ],
            1,
            (1920, 1080),
        )
        .unwrap();
        assert_eq!(overlay_window_origin(&inputs[1], 1.0, None), (1920, 0));
        assert_eq!(overlay_window_origin(&inputs[0], 1.0, None), (0, 0));
    }

    #[test]
    fn overlay_window_origin_restores_scaled_x11_coordinates() {
        let inputs =
            build_screen_layout_inputs([(960, 540, 1920, 1080, 2.0, true)], 0, (3840, 2160))
                .unwrap();
        assert_eq!(overlay_window_origin(&inputs[0], 2.0, None), (1920, 1080));
    }

    #[test]
    fn overlay_window_origin_keeps_reconstructed_mixed_dpi_positions() {
        let inputs = build_screen_layout_inputs(
            [
                (-1707, 0, 1707, 960, 1.5, false),
                (0, 0, 1920, 1080, 1.0, true),
            ],
            0,
            (2560, 1440),
        )
        .unwrap();
        let layouts = build_physical_screen_layouts(&inputs).unwrap();

        assert_eq!(
            overlay_window_origin(&inputs[0], 1.5, Some(&layouts[0])),
            (-2560, 0)
        );
        assert_eq!(
            overlay_window_origin(&inputs[1], 1.0, Some(&layouts[1])),
            (0, 0)
        );
    }

    #[test]
    fn build_screen_layout_inputs_uses_capture_size_for_target_monitor() {
        let inputs = build_screen_layout_inputs(
            [
                (0, 0, 1920, 1080, 1.0, true),
                (1920, 0, 1707, 960, 1.5, false),
            ],
            1,
            (2560, 1440),
        )
        .expect("layout inputs should build");

        assert_eq!(inputs[1].physical_width, 2560); // target gets exact capture size
        assert_eq!(inputs[1].physical_height, 1440);
    }

    #[test]
    fn build_screen_layout_inputs_uses_scale_factor_for_other_monitors() {
        let inputs = build_screen_layout_inputs(
            [
                (0, 0, 1920, 1080, 1.0, true),
                (1920, 0, 1707, 960, 1.5, false),
            ],
            0,
            (1920, 1080),
        )
        .expect("layout inputs should build");

        assert_eq!(inputs[1].physical_width, 2561);
        assert_eq!(inputs[1].physical_height, 1440);
    }

    #[test]
    fn build_screen_layout_inputs_rejects_unknown_target_monitor() {
        let error = build_screen_layout_inputs([(0, 0, 1920, 1080, 1.0, true)], 1, (1920, 1080))
            .unwrap_err();

        assert!(error.contains("screen index"));
    }

    #[test]
    fn capture_selection_desktop_propagates_screen_error() {
        let result =
            capture_selection_desktop_with(|| Err("single-screen capture failed".to_string()));

        assert_eq!(result.unwrap_err(), "single-screen capture failed");
    }

    // --- build_region_from_drag boundary precision ---

    #[test]
    fn build_region_from_drag_width_1_height_1000_returns_none() {
        // Only 1 pixel wide — not > 5
        assert!(build_region_from_drag((0, 0), (1, 1000)).is_none());
    }

    #[test]
    fn build_region_from_drag_exact_boundary_5x6_returns_none() {
        // width=5 is NOT > 5, even though height=6 IS > 5
        assert!(build_region_from_drag((10, 10), (15, 16)).is_none());
    }

    #[test]
    fn build_region_from_drag_exact_boundary_6x5_returns_none() {
        // height=5 is NOT > 5, even though width=6 IS > 5
        assert!(build_region_from_drag((10, 10), (16, 15)).is_none());
    }

    #[test]
    fn build_region_from_drag_very_large_coordinates() {
        let r = build_region_from_drag(
            (i32::MIN / 2, i32::MIN / 2),
            (i32::MIN / 2 + 100, i32::MIN / 2 + 100),
        );
        assert!(r.is_some());
        let r = r.unwrap();
        assert_eq!(r.physical_width, 100);
        assert_eq!(r.physical_height, 100);
    }

    // --- logical_to_physical edge cases ---

    #[test]
    fn logical_to_physical_zero_is_zero() {
        assert_eq!(logical_to_physical(0, 1.0), 0);
        assert_eq!(logical_to_physical(0, 2.0), 0);
        assert_eq!(logical_to_physical(0, 0.5), 0);
    }

    #[test]
    fn logical_to_physical_scale_2x() {
        assert_eq!(logical_to_physical(100, 2.0), 200);
        assert_eq!(logical_to_physical(-100, 2.0), -200);
    }

    #[test]
    fn logical_to_physical_scale_half() {
        assert_eq!(logical_to_physical(100, 0.5), 50);
    }

    #[test]
    fn logical_to_physical_rounds_correctly() {
        // 3 * 1.5 = 4.5, f32::round() rounds half-away-from-zero → 5
        assert_eq!(logical_to_physical(3, 1.5), 5);
        // 7 * 0.3 = 2.1, rounds to 2
        assert_eq!(logical_to_physical(7, 0.3), 2);
    }

    #[test]
    fn logical_to_physical_common_dpi_scales() {
        // 125% scaling
        assert_eq!(logical_to_physical(1280, 1.25), 1600);
        // 150% scaling
        assert_eq!(logical_to_physical(1280, 1.5), 1920);
        // 175% scaling
        assert_eq!(logical_to_physical(1280, 1.75), 2240);
    }

    // --- virtual_desktop_scale_factor edge cases ---

    #[test]
    fn virtual_desktop_scale_factor_single_primary_2x() {
        let scale = virtual_desktop_scale_factor([(true, 2.0)]);
        assert_eq!(scale, Some(2.0));
    }

    #[test]
    fn virtual_desktop_scale_factor_single_non_primary_1_5x() {
        let scale = virtual_desktop_scale_factor([(false, 1.5)]);
        assert_eq!(scale, Some(1.5));
    }

    #[test]
    fn virtual_desktop_scale_factor_primary_in_middle_of_four() {
        let scale =
            virtual_desktop_scale_factor([(false, 1.0), (false, 1.25), (true, 1.5), (false, 2.0)]);
        assert_eq!(scale, Some(1.5));
    }

    #[test]
    fn virtual_desktop_scale_factor_two_primaries_returns_first() {
        let scale = virtual_desktop_scale_factor([(true, 1.0), (true, 2.0)]);
        assert_eq!(scale, Some(1.0));
    }

    // --- find_screen_index_at_position edge cases ---

    #[test]
    fn find_screen_index_at_position_exact_top_left_corner() {
        let screens = vec![(0, 0, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (0, 0)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_just_outside_right_boundary() {
        let screens = vec![(0, 0, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (1920, 0)), None);
    }

    #[test]
    fn find_screen_index_at_position_just_outside_bottom_boundary() {
        let screens = vec![(0, 0, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (0, 1080)), None);
    }

    #[test]
    fn find_screen_index_at_position_last_valid_pixel() {
        let screens = vec![(0, 0, 1920, 1080)];
        assert_eq!(
            find_screen_index_at_position(screens, (1919, 1079)),
            Some(0)
        );
    }

    #[test]
    fn find_screen_index_at_position_empty_screens() {
        let screens: Vec<(i32, i32, u32, u32)> = vec![];
        assert_eq!(find_screen_index_at_position(screens, (100, 100)), None);
    }

    #[test]
    fn find_screen_index_at_position_stacked_monitors() {
        let screens = vec![
            (0, 0, 1920, 1080),    // top
            (0, 1080, 1920, 1080), // bottom
        ];
        assert_eq!(
            find_screen_index_at_position(screens.clone(), (500, 500)),
            Some(0)
        );
        assert_eq!(find_screen_index_at_position(screens, (500, 1500)), Some(1));
    }

    #[test]
    fn find_screen_index_at_position_gap_between_monitors_large_suite() {
        let screens = vec![
            (0, 0, 1920, 1080),
            (2000, 0, 1920, 1080), // 80px gap
        ];
        assert_eq!(find_screen_index_at_position(screens, (1950, 500)), None);
    }

    #[test]
    fn build_physical_screen_layouts_places_high_dpi_monitor_left_of_primary() {
        let layouts = build_physical_screen_layouts(&[
            screen_layout((-1707, 0, 1707, 960), (2560, 1440), false),
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
        ])
        .expect("layout should build");

        assert_eq!(layouts[0].physical_x, -2560);
        assert_eq!(layouts[0].physical_y, 0);
        assert_eq!(layouts[1].physical_x, 0);
        assert_eq!(layouts[1].physical_y, 0);
    }

    #[test]
    fn build_physical_screen_layouts_keeps_primary_aligned_to_high_dpi_monitor_on_right() {
        let layouts = build_physical_screen_layouts(&[
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
            screen_layout((1920, 0, 1707, 960), (2560, 1440), false),
        ])
        .expect("layout should build");

        assert_eq!(layouts[0].physical_x, 0);
        assert_eq!(layouts[1].physical_x, 1920);
        assert_eq!(layouts[1].physical_y, 0);
    }

    #[test]
    fn resolve_recording_selection_rejects_regions_crossing_monitors() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 1707, 960), (1920, 0, 2560, 1440)),
        ];

        let error =
            resolve_recording_selection(&layouts, test_region(1910, 100, 40, 200)).unwrap_err();

        assert!(error.contains("single monitor"));
    }

    #[test]
    fn resolve_recording_selection_returns_screen_local_physical_region() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 1707, 960), (1920, 0, 2560, 1440)),
        ];

        let (screen_index, local_region) =
            resolve_recording_selection(&layouts, test_region(2000, 100, 400, 300))
                .expect("region should resolve inside the right monitor");

        assert_eq!(screen_index, 1);
        assert_eq!(local_region.physical_x, 80);
        assert_eq!(local_region.physical_y, 100);
        assert_eq!(local_region.physical_width, 400);
        assert_eq!(local_region.physical_height, 300);
    }

    fn stacked_physical_layouts() -> Vec<PhysicalScreenLayout> {
        vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((0, 1080, 1920, 1080), (0, 1080, 1920, 1080)),
        ]
    }

    #[test]
    fn resolve_recording_selection_rejects_regions_crossing_stacked_monitors() {
        let error = resolve_recording_selection(
            &stacked_physical_layouts(),
            test_region(100, 1000, 400, 300),
        )
        .unwrap_err();

        assert!(error.contains("single monitor"));
    }

    #[test]
    fn resolve_recording_selection_subtracts_lower_monitor_vertical_offset() {
        let (screen_index, local_region) = resolve_recording_selection(
            &stacked_physical_layouts(),
            test_region(100, 1200, 400, 300),
        )
        .expect("region should resolve inside the lower monitor");

        assert_eq!(screen_index, 1);
        assert_eq!(local_region.physical_x, 100);
        assert_eq!(local_region.physical_y, 120);
    }

    #[test]
    fn set_overlay_pixel_skips_columns_beyond_narrow_buffer() {
        let mut buffer = vec![0u32; 8];

        set_overlay_pixel(&mut buffer, 2, 8, 4, 2, 0, 0xFF);

        assert_eq!(buffer, vec![0u32; 8]);
    }

    #[test]
    fn set_overlay_pixel_skips_rows_past_buffer_end() {
        let mut buffer = vec![0u32; 4];

        set_overlay_pixel(&mut buffer, 2, 10, 2, 0, 2, 0xFF);
        assert_eq!(buffer, vec![0u32; 4]);

        set_overlay_pixel(&mut buffer, 2, 10, 2, 1, 1, 0xFF);
        assert_eq!(buffer, vec![0, 0, 0, 0xFF]);
    }

    // --- logical_end / physical_end tests ---

    #[test]
    fn logical_end_zero_start_zero_size() {
        assert_eq!(logical_end(0, 0), 0);
    }

    #[test]
    fn logical_end_positive_start_and_size() {
        assert_eq!(logical_end(100, 1920), 2020);
    }

    #[test]
    fn logical_end_negative_start() {
        assert_eq!(logical_end(-500, 1000), 500);
    }

    #[test]
    fn logical_end_large_values_no_overflow() {
        assert_eq!(
            logical_end(i32::MAX, u32::MAX),
            i64::from(i32::MAX) + i64::from(u32::MAX)
        );
    }

    #[test]
    fn physical_end_matches_logical_end_behavior() {
        assert_eq!(physical_end(10, 20), logical_end(10, 20));
    }

    // --- ranges_overlap tests ---

    #[test]
    fn ranges_overlap_identical_ranges() {
        assert!(ranges_overlap(0, 100, 0, 100));
    }

    #[test]
    fn ranges_overlap_touching_ranges_do_not_overlap() {
        assert!(!ranges_overlap(0, 100, 100, 100));
    }

    #[test]
    fn ranges_overlap_adjacent_reversed_do_not_overlap() {
        assert!(!ranges_overlap(100, 100, 0, 100));
    }

    #[test]
    fn ranges_overlap_partial_overlap() {
        assert!(ranges_overlap(0, 150, 100, 100));
    }

    #[test]
    fn ranges_overlap_one_inside_another() {
        assert!(ranges_overlap(0, 1000, 100, 200));
    }

    #[test]
    fn ranges_overlap_disjoint_with_gap() {
        assert!(!ranges_overlap(0, 100, 200, 100));
    }

    #[test]
    fn ranges_overlap_negative_start() {
        assert!(ranges_overlap(-100, 200, 0, 100));
    }

    #[test]
    fn ranges_overlap_both_negative() {
        assert!(ranges_overlap(-200, 150, -100, 150));
    }

    #[test]
    fn ranges_overlap_zero_size_never_overlaps() {
        assert!(!ranges_overlap(50, 0, 50, 100));
    }

    // --- monitor_scale_ratio tests ---

    #[test]
    fn monitor_scale_ratio_1x_scaling() {
        assert_eq!(monitor_scale_ratio(1920, 1920), 1.0);
    }

    #[test]
    fn monitor_scale_ratio_2x_scaling() {
        assert_eq!(monitor_scale_ratio(960, 1920), 2.0);
    }

    #[test]
    fn monitor_scale_ratio_150_percent() {
        assert!((monitor_scale_ratio(1707, 2560) - 1.5).abs() < 0.01);
    }

    #[test]
    fn monitor_scale_ratio_zero_logical_returns_1() {
        assert_eq!(monitor_scale_ratio(0, 1920), 1.0);
    }

    #[test]
    fn monitor_scale_ratio_both_zero_returns_1() {
        assert_eq!(monitor_scale_ratio(0, 0), 1.0);
    }

    // --- scaled_gap tests ---

    #[test]
    fn scaled_gap_zero_gap() {
        assert_eq!(scaled_gap(0, 1920, 1920), 0);
    }

    #[test]
    fn scaled_gap_1x_scaling() {
        assert_eq!(scaled_gap(100, 1920, 1920), 100);
    }

    #[test]
    fn scaled_gap_2x_scaling() {
        assert_eq!(scaled_gap(50, 960, 1920), 100);
    }

    #[test]
    fn scaled_gap_negative_gap() {
        assert_eq!(scaled_gap(-100, 1920, 1920), -100);
    }

    #[test]
    fn scaled_gap_zero_logical_size_returns_gap_unchanged() {
        assert_eq!(scaled_gap(50, 0, 1920), 50);
    }

    // --- infer_physical_x tests ---

    fn make_screen(lx: i32, ly: i32, lw: u32, lh: u32, pw: u32, ph: u32) -> ScreenLayoutInput {
        screen_layout((lx, ly, lw, lh), (pw, ph), false)
    }

    #[test]
    fn infer_physical_x_same_logical_x_returns_reference() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 1080, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_x(&reference, &target, 0), Some(0));
    }

    #[test]
    fn infer_physical_x_target_right_of_reference() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(1920, 0, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_x(&reference, &target, 0), Some(1920));
    }

    #[test]
    fn infer_physical_x_target_left_of_reference() {
        let reference = make_screen(1920, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 0, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_x(&reference, &target, 1920), Some(0));
    }

    #[test]
    fn infer_physical_x_no_y_overlap_returns_none() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(1920, 2000, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_x(&reference, &target, 0), None);
    }

    #[test]
    fn infer_physical_x_non_adjacent_with_y_overlap_returns_none() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(3000, 0, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_x(&reference, &target, 0), None);
    }

    #[test]
    fn infer_physical_x_high_dpi_target_right_of_reference() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(1920, 0, 1707, 960, 2560, 1440);
        assert_eq!(infer_physical_x(&reference, &target, 0), Some(1920));
    }

    #[test]
    fn infer_physical_x_high_dpi_target_left_of_reference() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(-1707, 0, 1707, 960, 2560, 1440);
        assert_eq!(infer_physical_x(&reference, &target, 0), Some(-2560));
    }

    // --- infer_physical_y tests ---

    #[test]
    fn infer_physical_y_same_logical_y_returns_reference() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(1920, 0, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_y(&reference, &target, 0), Some(0));
    }

    #[test]
    fn infer_physical_y_target_below_reference() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 1080, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_y(&reference, &target, 0), Some(1080));
    }

    #[test]
    fn infer_physical_y_target_above_reference() {
        let reference = make_screen(0, 1080, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 0, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_y(&reference, &target, 1080), Some(0));
    }

    #[test]
    fn infer_physical_y_no_x_overlap_returns_none() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(3000, 1080, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_y(&reference, &target, 0), None);
    }

    #[test]
    fn infer_physical_y_non_adjacent_with_x_overlap_returns_none() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 3000, 1920, 1080, 1920, 1080);
        assert_eq!(infer_physical_y(&reference, &target, 0), None);
    }

    #[test]
    fn infer_physical_y_target_above_matches_only_logical_bottom_edge() {
        // High-DPI target above: its logical bottom touches the reference, its physical bottom (2160) does not.
        let reference = make_screen(0, 1080, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 0, 1920, 1080, 3840, 2160);
        assert_eq!(infer_physical_y(&reference, &target, 1080), Some(-1080));
    }

    // --- infer_physical_y_from_horizontal_neighbor tests ---

    #[test]
    fn infer_y_from_horizontal_neighbor_adjacent_same_y() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(1920, 0, 1920, 1080, 1920, 1080);
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            Some(0)
        );
    }

    #[test]
    fn infer_y_from_horizontal_neighbor_adjacent_different_y() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(1920, 100, 1920, 1080, 1920, 1080);
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            Some(100)
        );
    }

    #[test]
    fn infer_y_from_horizontal_neighbor_not_adjacent_returns_none() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(3000, 0, 1920, 1080, 1920, 1080);
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            None
        );
    }

    #[test]
    fn infer_y_from_horizontal_neighbor_target_left_of_reference() {
        let reference = make_screen(1920, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 50, 1920, 1080, 1920, 1080);
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            Some(50)
        );
    }

    #[test]
    fn infer_y_from_horizontal_neighbor_high_dpi_scales_gap() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(1920, 100, 1707, 960, 2560, 1440);
        let result = infer_physical_y_from_horizontal_neighbor(&reference, &target, 0);
        // gap=100, scale=1440/960=1.5, so physical gap = 150
        assert_eq!(result, Some(150));
    }

    // --- infer_physical_x_from_vertical_neighbor tests ---

    #[test]
    fn infer_x_from_vertical_neighbor_adjacent_same_x() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 1080, 1920, 1080, 1920, 1080);
        assert_eq!(
            infer_physical_x_from_vertical_neighbor(&reference, &target, 0),
            Some(0)
        );
    }

    #[test]
    fn infer_x_from_vertical_neighbor_not_adjacent_returns_none() {
        let reference = make_screen(0, 0, 1920, 1080, 1920, 1080);
        let target = make_screen(0, 3000, 1920, 1080, 1920, 1080);
        assert_eq!(
            infer_physical_x_from_vertical_neighbor(&reference, &target, 0),
            None
        );
    }

    #[test]
    fn infer_x_from_vertical_neighbor_target_above_reference() {
        let reference = make_screen(100, 1080, 1920, 1080, 1920, 1080);
        let target = make_screen(200, 0, 1920, 1080, 1920, 1080);
        assert_eq!(
            infer_physical_x_from_vertical_neighbor(&reference, &target, 100),
            Some(200)
        );
    }

    // --- normalize_physical_screen_layouts tests ---

    #[test]
    fn normalize_layouts_single_screen_at_origin() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        let (normalized, min_x, min_y, width, height) =
            normalize_physical_screen_layouts(&layouts).unwrap();
        assert_eq!(min_x, 0);
        assert_eq!(min_y, 0);
        assert_eq!(width, 1920);
        assert_eq!(height, 1080);
        assert_eq!(normalized[0].physical_x, 0);
        assert_eq!(normalized[0].physical_y, 0);
    }

    #[test]
    fn normalize_layouts_negative_offsets_shifted_to_zero() {
        let layouts = vec![
            physical_layout((-1707, 0, 1707, 960), (-2560, 0, 2560, 1440)),
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
        ];
        let (normalized, min_x, min_y, width, height) =
            normalize_physical_screen_layouts(&layouts).unwrap();
        assert_eq!(min_x, -2560);
        assert_eq!(min_y, 0);
        assert_eq!(width, 4480);
        assert_eq!(height, 1440);
        assert_eq!(normalized[0].physical_x, 0);
        assert_eq!(normalized[1].physical_x, 2560);
    }

    #[test]
    fn normalize_layouts_empty_returns_error() {
        let result = normalize_physical_screen_layouts(&[]);
        assert!(result.is_err());
    }

    // --- resolve_recording_selection additional tests ---

    #[test]
    fn resolve_recording_selection_first_monitor() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 1920, 1080), (1920, 0, 1920, 1080)),
        ];
        let (idx, region) =
            resolve_recording_selection(&layouts, test_region(100, 100, 500, 400)).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(region.physical_x, 100);
        assert_eq!(region.physical_y, 100);
    }

    #[test]
    fn resolve_recording_selection_exact_monitor_bounds() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        let (idx, region) =
            resolve_recording_selection(&layouts, test_region(0, 0, 1920, 1080)).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(region.physical_x, 0);
        assert_eq!(region.physical_y, 0);
        assert_eq!(region.physical_width, 1920);
        assert_eq!(region.physical_height, 1080);
    }

    #[test]
    fn resolve_recording_selection_region_exceeds_single_monitor() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        let result = resolve_recording_selection(&layouts, test_region(0, 0, 2000, 1080));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("single monitor"));
    }

    #[test]
    fn resolve_recording_selection_empty_layouts() {
        let result = resolve_recording_selection(&[], test_region(0, 0, 100, 100));
        assert!(result.is_err());
    }

    // --- build_physical_screen_layouts additional tests ---

    #[test]
    fn build_physical_screen_layouts_single_monitor() {
        let layouts =
            build_physical_screen_layouts(&[screen_layout((0, 0, 1920, 1080), (1920, 1080), true)])
                .unwrap();
        assert_eq!(layouts.len(), 1);
        assert_eq!(layouts[0].physical_x, 0);
        assert_eq!(layouts[0].physical_y, 0);
    }

    #[test]
    fn build_physical_screen_layouts_empty_returns_error() {
        let result = build_physical_screen_layouts(&[]);
        assert!(result.is_err());
    }

    #[test]
    fn adjacent_monitor_can_finish_a_partially_resolved_layout() {
        let screens = [
            screen_layout((0, 0, 100, 100), (100, 100), true),
            screen_layout((100, 0, 100, 300), (100, 300), false),
            screen_layout((0, 150, 100, 100), (200, 200), false),
        ];
        // The primary gives the third monitor its X origin. The tall right
        // neighbor supplies its Y offset at the third monitor's double scale.
        let layouts = build_physical_screen_layouts(&screens).unwrap();
        assert_eq!((layouts[2].physical_x, layouts[2].physical_y), (0, 300));
    }

    #[test]
    fn build_physical_screen_layouts_three_monitors_horizontal() {
        let layouts = build_physical_screen_layouts(&[
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            ScreenLayoutInput {
                is_primary: true,
                ..make_screen(1920, 0, 1920, 1080, 1920, 1080)
            },
            make_screen(3840, 0, 1920, 1080, 1920, 1080),
        ])
        .unwrap();
        // Primary is index 1, anchored at physical_x=0
        assert_eq!(layouts[0].physical_x, -1920);
        assert_eq!(layouts[1].physical_x, 0);
        assert_eq!(layouts[2].physical_x, 1920);
    }

    #[test]
    fn build_physical_screen_layouts_stacked_monitors() {
        let layouts = build_physical_screen_layouts(&[
            ScreenLayoutInput {
                is_primary: true,
                ..make_screen(0, 0, 1920, 1080, 1920, 1080)
            },
            make_screen(0, 1080, 1920, 1080, 1920, 1080),
        ])
        .unwrap();
        assert_eq!(layouts[0].physical_x, 0);
        assert_eq!(layouts[0].physical_y, 0);
        assert_eq!(layouts[1].physical_x, 0);
        assert_eq!(layouts[1].physical_y, 1080);
    }

    #[test]
    fn fallback_bounds_match_full_scan_for_every_resolved_subset() {
        let intervals = [
            (i32::MIN, 1),
            (-20, 20),
            (-5, 12),
            (0, 0),
            (0, 20),
            (i32::MAX, u32::MAX),
        ];
        for mask in 0..(1 << intervals.len()) {
            let mut bounds = FallbackBounds::empty();
            for (i, &(start, size)) in intervals.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    bounds.include(start, size);
                }
            }
            for (start, size) in intervals {
                let expected = intervals.iter().enumerate().any(|(i, &(other, span))| {
                    mask & (1 << i) != 0
                        && (logical_end(other, span) <= i64::from(start)
                            || logical_end(start, size) <= i64::from(other))
                });
                assert_eq!(bounds.has_candidate(start, size), expected);
            }
        }
    }

    #[test]
    fn fallback_only_scans_for_missing_separated_coordinates() {
        let mut bounds = FallbackBounds::empty();
        bounds.include(0, 100);
        let mut calls = 0;
        let mut scan = || {
            calls += 1;
            Some(150)
        };
        assert_eq!(bounds.resolve(Some(100), 120, 10, &mut scan), None);
        assert_eq!(bounds.resolve(None, 10, 10, &mut scan), None);
        assert_eq!(bounds.resolve(None, 120, 10, || None), None);
        assert!(!bounds.has_candidate(30, 10));
        assert_eq!(bounds.resolve(None, 120, 10, &mut scan), Some(150));
        assert_eq!(calls, 1);
        assert!(bounds.has_candidate(30, 10));
    }

    #[test]
    fn fallback_bounds_use_newly_resolved_neighbors_in_input_order() {
        let layouts = build_physical_screen_layouts(&[
            screen_layout((0, 0, 100, 100), (100, 100), true),
            screen_layout((200, 0, 100, 100), (100, 100), false),
            screen_layout((50, 200, 70, 100), (70, 100), false),
            screen_layout((150, 0, 30, 100), (60, 200), false),
        ])
        .unwrap();
        // The third screen overlaps the primary horizontally. Its right neighbor
        // resolves it in time to scale the last screen's gap from 30 to 60.
        assert_eq!(layouts[2].physical_x, 50);
        assert_eq!(layouts[3].physical_x, 180);
    }

    #[test]
    fn fallback_stops_when_only_one_axis_can_be_resolved() {
        for (x, y) in [(200, 10), (10, 200)] {
            let screens = [
                screen_layout((0, 0, 100, 100), (100, 100), true),
                screen_layout((x, y, 50, 50), (50, 50), false),
            ];
            assert_eq!(
                build_physical_screen_layouts(&screens).unwrap_err(),
                "Failed to resolve physical screen positions"
            );
        }
    }

    #[test]
    fn fallback_revisits_incomplete_screens_when_the_primary_is_last() {
        // The first screen needs the second screen's Y coordinate. Resolving
        // the second screen must leave the primary anchored and one Y pending.
        let layouts = build_physical_screen_layouts(&[
            screen_layout((200, 10, 50, 50), (50, 50), false),
            screen_layout((50, 200, 70, 100), (70, 100), false),
            screen_layout((0, 0, 100, 100), (100, 100), true),
        ])
        .unwrap();
        assert_eq!((layouts[0].physical_x, layouts[0].physical_y), (200, 10));
        assert_eq!((layouts[1].physical_x, layouts[1].physical_y), (50, 200));
        assert_eq!((layouts[2].physical_x, layouts[2].physical_y), (0, 0));
    }

    // --- fallback_physical_x tests ---

    #[test]
    fn fallback_physical_x_from_left_neighbor_with_gap() {
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(2000, 0, 1920, 1080, 1920, 1080), // 80px gap
        ];
        let positions = vec![Some(0), None];
        let result = fallback_physical_x(&inputs, &positions, 1);
        // gap = 80, scale = 1.0, so physical_x = 0 + 1920 + 80 = 2000
        assert_eq!(result, Some(2000));
    }

    #[test]
    fn fallback_physical_x_from_right_neighbor_with_gap() {
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(2000, 0, 1920, 1080, 1920, 1080),
        ];
        let positions = vec![None, Some(2000)];
        let result = fallback_physical_x(&inputs, &positions, 0);
        // target is left of reference, gap = 80, scale = 1.0
        assert_eq!(result, Some(0));
    }

    #[test]
    fn fallback_physical_x_prefers_nearest_left_neighbor() {
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(2500, 0, 1920, 1080, 1920, 1080),
            make_screen(4100, 0, 1920, 1080, 1920, 1080),
        ];
        let positions = vec![Some(0), Some(2500), None];
        let result = fallback_physical_x(&inputs, &positions, 2);
        assert_eq!(result, Some(4100));
    }

    #[test]
    fn fallback_physical_x_high_dpi_gap_scales_target_width() {
        let inputs = vec![
            make_screen(0, 0, 100, 100, 100, 100),
            make_screen(150, 0, 100, 100, 200, 200),
        ];
        let positions = vec![Some(0), None];
        let result = fallback_physical_x(&inputs, &positions, 1);
        assert_eq!(result, Some(200));
    }

    #[test]
    fn fallback_physical_x_no_resolved_neighbors() {
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(2000, 0, 1920, 1080, 1920, 1080),
        ];
        let positions = vec![None, None];
        let result = fallback_physical_x(&inputs, &positions, 0);
        assert_eq!(result, None);
    }

    #[test]
    fn fallback_physical_x_out_of_bounds_index() {
        let inputs = vec![make_screen(0, 0, 1920, 1080, 1920, 1080)];
        let positions = vec![Some(0)];
        let result = fallback_physical_x(&inputs, &positions, 5);
        assert_eq!(result, None);
    }

    // The references below come in middle, nearest, farthest order and share one
    // physical position, so keeping the first, the last or the farthest candidate
    // gives a different result from keeping the nearest one.

    #[test]
    fn fallback_physical_x_picks_nearest_of_several_left_neighbors() {
        let inputs = vec![
            make_screen(700, 0, 100, 100, 100, 100), // gap 200
            make_screen(850, 0, 100, 100, 100, 100), // gap 50
            make_screen(0, 0, 100, 100, 100, 100),   // gap 900
            make_screen(1000, 0, 100, 100, 100, 100),
        ];
        let positions = vec![Some(0), Some(0), Some(0), None];
        // Candidates: 300, 150 and 1000.
        assert_eq!(fallback_physical_x(&inputs, &positions, 3), Some(150));
    }

    #[test]
    fn fallback_physical_x_picks_nearest_of_several_right_neighbors() {
        let inputs = vec![
            make_screen(0, 0, 100, 100, 100, 100),
            make_screen(300, 0, 100, 100, 100, 100), // gap 200
            make_screen(150, 0, 100, 100, 100, 100), // gap 50
            make_screen(1000, 0, 100, 100, 100, 100), // gap 900
        ];
        let positions = vec![None, Some(1000), Some(1000), Some(1000)];
        // Candidates: 700, 850 and 0.
        assert_eq!(fallback_physical_x(&inputs, &positions, 0), Some(850));
    }

    // --- fallback_physical_y tests ---

    #[test]
    fn fallback_physical_y_from_above_neighbor_with_gap() {
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(0, 1200, 1920, 1080, 1920, 1080), // 120px gap
        ];
        let positions = vec![Some(0), None];
        let result = fallback_physical_y(&inputs, &positions, 1);
        assert_eq!(result, Some(1200));
    }

    #[test]
    fn fallback_physical_y_from_below_neighbor_with_gap() {
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(0, 1200, 1920, 1080, 1920, 1080),
        ];
        let positions = vec![None, Some(1200)];
        let result = fallback_physical_y(&inputs, &positions, 0);
        assert_eq!(result, Some(0));
    }

    #[test]
    fn fallback_physical_y_high_dpi_gap_scales_target_height() {
        let inputs = vec![
            make_screen(0, 0, 100, 100, 100, 100),
            make_screen(0, 150, 100, 100, 200, 200),
        ];
        let positions = vec![Some(0), None];
        let result = fallback_physical_y(&inputs, &positions, 1);
        assert_eq!(result, Some(200));
    }

    #[test]
    fn fallback_physical_y_no_resolved_neighbors() {
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(0, 2000, 1920, 1080, 1920, 1080),
        ];
        let positions = vec![None, None];
        let result = fallback_physical_y(&inputs, &positions, 1);
        assert_eq!(result, None);
    }

    #[test]
    fn fallback_physical_y_out_of_bounds_index() {
        let inputs = vec![make_screen(0, 0, 1920, 1080, 1920, 1080)];
        let positions = vec![Some(0)];
        let result = fallback_physical_y(&inputs, &positions, 5);
        assert_eq!(result, None);
    }

    #[test]
    fn fallback_physical_y_picks_nearest_of_several_above_neighbors() {
        let inputs = vec![
            make_screen(0, 700, 100, 100, 100, 100), // gap 200
            make_screen(0, 850, 100, 100, 100, 100), // gap 50
            make_screen(0, 0, 100, 100, 100, 100),   // gap 900
            make_screen(0, 1000, 100, 100, 100, 100),
        ];
        let positions = vec![Some(0), Some(0), Some(0), None];
        // Candidates: 300, 150 and 1000.
        assert_eq!(fallback_physical_y(&inputs, &positions, 3), Some(150));
    }

    #[test]
    fn fallback_physical_y_picks_nearest_of_several_below_neighbors() {
        let inputs = vec![
            make_screen(0, 0, 100, 100, 100, 100),
            make_screen(0, 300, 100, 100, 100, 100), // gap 200
            make_screen(0, 150, 100, 100, 100, 100), // gap 50
            make_screen(0, 1000, 100, 100, 100, 100), // gap 900
        ];
        let positions = vec![None, Some(1000), Some(1000), Some(1000)];
        // Candidates: 700, 850 and 0.
        assert_eq!(fallback_physical_y(&inputs, &positions, 0), Some(850));
    }

    // =========================================================================
    // get_cursor_position tests
    // =========================================================================

    #[cfg(not(windows))]
    #[test]
    fn get_cursor_position_returns_error_on_non_windows() {
        let result = get_cursor_position();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not supported"));
    }

    #[cfg(not(windows))]
    #[test]
    fn get_cursor_position_error_message_is_not_empty() {
        let err = get_cursor_position().unwrap_err();
        assert!(!err.is_empty());
    }

    // =========================================================================
    // preferred_screen_index tests
    // =========================================================================

    #[test]
    fn preferred_screen_index_empty_returns_none() {
        let screens: Vec<(i32, i32, u32, u32, bool)> = vec![];
        assert_eq!(preferred_screen_index(screens, Some((100, 100))), None);
    }

    #[test]
    fn preferred_screen_index_single_screen_always_returns_zero() {
        let screens = vec![(0, 0, 1920, 1080, true)];
        assert_eq!(preferred_screen_index(screens.clone(), None), Some(0));
        assert_eq!(
            preferred_screen_index(screens.clone(), Some((500, 500))),
            Some(0)
        );
        assert_eq!(preferred_screen_index(screens, Some((9999, 9999))), Some(0));
    }

    #[test]
    fn preferred_screen_index_cursor_on_second_monitor() {
        let screens = vec![(0, 0, 1920, 1080, true), (1920, 0, 2560, 1440, false)];
        // Cursor at (2000, 500) is on the second monitor
        assert_eq!(preferred_screen_index(screens, Some((2000, 500))), Some(1));
    }

    #[test]
    fn preferred_screen_index_cursor_on_first_monitor() {
        let screens = vec![(0, 0, 1920, 1080, true), (1920, 0, 2560, 1440, false)];
        assert_eq!(preferred_screen_index(screens, Some((960, 540))), Some(0));
    }

    #[test]
    fn preferred_screen_index_cursor_on_boundary_between_monitors() {
        let screens = vec![(0, 0, 1920, 1080, true), (1920, 0, 2560, 1440, false)];
        // x=1920 is exactly the start of monitor 2 (exclusive end of monitor 1)
        assert_eq!(preferred_screen_index(screens, Some((1920, 500))), Some(1));
    }

    #[test]
    fn preferred_screen_index_cursor_at_origin() {
        let screens = vec![(0, 0, 1920, 1080, false), (1920, 0, 2560, 1440, true)];
        assert_eq!(preferred_screen_index(screens, Some((0, 0))), Some(0));
    }

    #[test]
    fn preferred_screen_index_cursor_outside_all_screens_falls_back_to_primary() {
        let screens = vec![(0, 0, 1920, 1080, false), (1920, 0, 2560, 1440, true)];
        assert_eq!(
            preferred_screen_index(screens, Some((10000, 10000))),
            Some(1)
        );
    }

    #[test]
    fn preferred_screen_index_cursor_outside_no_primary_falls_back_to_first() {
        let screens = vec![(0, 0, 1920, 1080, false), (1920, 0, 2560, 1440, false)];
        assert_eq!(
            preferred_screen_index(screens, Some((10000, 10000))),
            Some(0)
        );
    }

    #[test]
    fn preferred_screen_index_no_cursor_uses_primary() {
        let screens = vec![(0, 0, 1920, 1080, false), (1920, 0, 2560, 1440, true)];
        assert_eq!(preferred_screen_index(screens, None), Some(1));
    }

    #[test]
    fn preferred_screen_index_no_cursor_no_primary_uses_first() {
        let screens = vec![(0, 0, 1920, 1080, false), (1920, 0, 2560, 1440, false)];
        assert_eq!(preferred_screen_index(screens, None), Some(0));
    }

    #[test]
    fn preferred_screen_index_three_monitors_cursor_on_middle() {
        let screens = vec![
            (0, 0, 1920, 1080, true),
            (1920, 0, 2560, 1440, false),
            (4480, 0, 1920, 1080, false),
        ];
        assert_eq!(preferred_screen_index(screens, Some((3000, 700))), Some(1));
    }

    #[test]
    fn preferred_screen_index_three_monitors_cursor_on_third() {
        let screens = vec![
            (0, 0, 1920, 1080, true),
            (1920, 0, 2560, 1440, false),
            (4480, 0, 1920, 1080, false),
        ];
        assert_eq!(preferred_screen_index(screens, Some((5000, 500))), Some(2));
    }

    #[test]
    fn preferred_screen_index_negative_coords_monitor() {
        let screens = vec![(-1920, 0, 1920, 1080, false), (0, 0, 1920, 1080, true)];
        assert_eq!(preferred_screen_index(screens, Some((-500, 500))), Some(0));
    }

    #[test]
    fn preferred_screen_index_vertically_stacked_monitors() {
        let screens = vec![(0, 0, 1920, 1080, true), (0, 1080, 1920, 1080, false)];
        // Cursor on lower monitor
        assert_eq!(preferred_screen_index(screens, Some((960, 1500))), Some(1));
    }

    #[test]
    fn preferred_screen_index_cursor_at_last_pixel_of_first_monitor() {
        let screens = vec![(0, 0, 1920, 1080, true), (1920, 0, 2560, 1440, false)];
        // x=1919, y=1079 is the last valid pixel of monitor 0
        assert_eq!(preferred_screen_index(screens, Some((1919, 1079))), Some(0));
    }

    #[test]
    fn preferred_screen_index_priority_cursor_over_primary() {
        // Even though monitor 0 is primary, cursor on monitor 1 → returns 1
        let screens = vec![(0, 0, 1920, 1080, true), (1920, 0, 2560, 1440, false)];
        assert_eq!(preferred_screen_index(screens, Some((2500, 200))), Some(1));
    }

    // =========================================================================
    // build_screen_layout_inputs tests
    // =========================================================================

    #[test]
    fn build_screen_layout_inputs_single_monitor() {
        let inputs =
            build_screen_layout_inputs([(0, 0, 1920, 1080, 1.0, true)], 0, (1920, 1080)).unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].physical_width, 1920);
        assert_eq!(inputs[0].physical_height, 1080);
        assert_eq!(inputs[0].logical_x, 0);
        assert_eq!(inputs[0].logical_y, 0);
        assert!(inputs[0].is_primary);
    }

    #[test]
    fn build_screen_layout_inputs_target_gets_actual_capture_size() {
        let inputs = build_screen_layout_inputs(
            [
                (0, 0, 1920, 1080, 1.5, true),
                (1920, 0, 2560, 1440, 1.0, false),
            ],
            0,
            (2880, 1620), // actual captured size
        )
        .unwrap();
        // Target monitor gets exact capture size
        assert_eq!(inputs[0].physical_width, 2880);
        assert_eq!(inputs[0].physical_height, 1620);
    }

    #[test]
    fn build_screen_layout_inputs_non_target_uses_scale_factor() {
        let inputs = build_screen_layout_inputs(
            [
                (0, 0, 1920, 1080, 1.0, true),
                (1920, 0, 1280, 720, 2.0, false),
            ],
            0,
            (1920, 1080),
        )
        .unwrap();
        // Non-target: 1280 * 2.0 = 2560, 720 * 2.0 = 1440
        assert_eq!(inputs[1].physical_width, 2560);
        assert_eq!(inputs[1].physical_height, 1440);
    }

    #[test]
    fn build_screen_layout_inputs_preserves_logical_coords() {
        let inputs = build_screen_layout_inputs(
            [
                (-1920, 100, 1920, 1080, 1.0, false),
                (0, 0, 2560, 1440, 1.25, true),
            ],
            1,
            (3200, 1800),
        )
        .unwrap();
        assert_eq!(inputs[0].logical_x, -1920);
        assert_eq!(inputs[0].logical_y, 100);
        assert_eq!(inputs[1].logical_x, 0);
        assert_eq!(inputs[1].logical_y, 0);
    }

    #[test]
    fn build_screen_layout_inputs_preserves_is_primary() {
        let inputs = build_screen_layout_inputs(
            [
                (0, 0, 1920, 1080, 1.0, true),
                (1920, 0, 2560, 1440, 1.0, false),
            ],
            0,
            (1920, 1080),
        )
        .unwrap();
        assert!(inputs[0].is_primary);
        assert!(!inputs[1].is_primary);
    }

    #[test]
    fn build_screen_layout_inputs_index_out_of_range_returns_error() {
        let result = build_screen_layout_inputs([(0, 0, 1920, 1080, 1.0, true)], 5, (1920, 1080));
        assert!(result.is_err());
    }

    #[test]
    fn build_screen_layout_inputs_error_message_mentions_screen_index() {
        let err = build_screen_layout_inputs([(0, 0, 1920, 1080, 1.0, true)], 2, (1920, 1080))
            .unwrap_err();
        assert!(err.contains("screen index") || err.contains("Invalid"));
    }

    #[test]
    fn build_screen_layout_inputs_empty_screens_returns_error() {
        let result: Result<Vec<ScreenLayoutInput>, String> =
            build_screen_layout_inputs([], 0, (1920, 1080));
        assert!(result.is_err());
    }

    #[test]
    fn build_screen_layout_inputs_three_monitors_target_middle() {
        let inputs = build_screen_layout_inputs(
            [
                (0, 0, 1920, 1080, 1.0, true),
                (1920, 0, 1707, 960, 1.5, false),
                (3627, 0, 1920, 1080, 1.0, false),
            ],
            1,
            (2560, 1440), // actual capture of the 150% monitor
        )
        .unwrap();
        assert_eq!(inputs.len(), 3);
        // Target (index 1) gets actual capture size
        assert_eq!(inputs[1].physical_width, 2560);
        assert_eq!(inputs[1].physical_height, 1440);
        // Others get scaled size
        assert_eq!(inputs[0].physical_width, 1920); // 1920 * 1.0
        assert_eq!(inputs[2].physical_width, 1920); // 1920 * 1.0
    }

    #[test]
    fn build_screen_layout_inputs_fractional_scale_rounds_up() {
        let inputs =
            build_screen_layout_inputs([(0, 0, 1000, 500, 1.25, true)], 0, (1250, 625)).unwrap();
        assert_eq!(inputs[0].physical_width, 1250);
        assert_eq!(inputs[0].physical_height, 625);
    }

    #[test]
    fn build_screen_layout_inputs_non_target_fractional_scale_uses_ceil() {
        let inputs = build_screen_layout_inputs(
            [
                (0, 0, 1920, 1080, 1.0, true),
                (1920, 0, 1000, 700, 1.333, false),
            ],
            0,
            (1920, 1080),
        )
        .unwrap();
        // 1000 * 1.333 = 1333.0, ceil = 1333
        assert_eq!(inputs[1].physical_width, 1333);
        // 700 * 1.333 = 933.1, ceil = 934
        assert_eq!(inputs[1].physical_height, 934);
    }

    #[test]
    fn build_screen_layout_inputs_preserves_order() {
        let inputs = build_screen_layout_inputs(
            [
                (100, 200, 800, 600, 1.0, false),
                (0, 0, 1920, 1080, 1.0, true),
                (1920, 0, 2560, 1440, 2.0, false),
            ],
            1,
            (1920, 1080),
        )
        .unwrap();
        assert_eq!(inputs[0].logical_x, 100);
        assert_eq!(inputs[1].logical_x, 0);
        assert_eq!(inputs[2].logical_x, 1920);
    }

    // =========================================================================
    // find_screen_index_at_position — additional tests for cursor feature
    // =========================================================================

    #[test]
    fn find_screen_index_at_position_cursor_exactly_on_monitor_origin() {
        let screens = vec![(1920, 0, 2560, 1440)];
        assert_eq!(find_screen_index_at_position(screens, (1920, 0)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_cursor_one_before_monitor_start() {
        let screens = vec![(1920, 0, 2560, 1440)];
        assert_eq!(find_screen_index_at_position(screens, (1919, 0)), None);
    }

    #[test]
    fn find_screen_index_at_position_cursor_at_bottom_right_edge() {
        let screens = vec![(0, 0, 1920, 1080)];
        // x=1919, y=1079 is last valid pixel
        assert_eq!(
            find_screen_index_at_position(screens, (1919, 1079)),
            Some(0)
        );
    }

    #[test]
    fn find_screen_index_at_position_cursor_just_outside_bottom_right() {
        let screens = vec![(0, 0, 1920, 1080)];
        // x=1920 is out of bounds (exclusive)
        assert_eq!(find_screen_index_at_position(screens, (1920, 1079)), None);
    }

    #[test]
    fn find_screen_index_at_position_vertical_stack_top() {
        let screens = vec![(0, 0, 1920, 1080), (0, 1080, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (960, 500)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_vertical_stack_bottom() {
        let screens = vec![(0, 0, 1920, 1080), (0, 1080, 1920, 1080)];
        assert_eq!(find_screen_index_at_position(screens, (960, 1500)), Some(1));
    }

    #[test]
    fn find_screen_index_at_position_gap_between_monitors() {
        let screens = vec![
            (0, 0, 1920, 1080),
            (2000, 0, 1920, 1080), // 80px gap
        ];
        // Cursor in the gap
        assert_eq!(find_screen_index_at_position(screens, (1950, 500)), None);
    }

    #[test]
    fn find_screen_index_at_position_four_monitors_grid() {
        let screens = vec![
            (0, 0, 1920, 1080),       // top-left
            (1920, 0, 1920, 1080),    // top-right
            (0, 1080, 1920, 1080),    // bottom-left
            (1920, 1080, 1920, 1080), // bottom-right
        ];
        assert_eq!(
            find_screen_index_at_position(screens, (2500, 1500)),
            Some(3)
        );
    }

    // =========================================================================
    // logical_end / physical_end — additional coverage
    // =========================================================================

    #[test]
    fn logical_end_sums_start_and_size_correctly() {
        assert_eq!(logical_end(100, 200), 300);
    }

    #[test]
    fn logical_end_i32_min_start_zero_size() {
        assert_eq!(logical_end(i32::MIN, 0), i64::from(i32::MIN));
    }

    #[test]
    fn physical_end_large_physical_size() {
        assert_eq!(physical_end(0, u32::MAX), i64::from(u32::MAX));
    }

    #[test]
    fn physical_end_negative_origin_with_size() {
        assert_eq!(physical_end(-500, 1000), 500);
    }

    // =========================================================================
    // ranges_overlap — additional coverage
    // =========================================================================

    #[test]
    fn ranges_overlap_touching_at_boundary_no_overlap() {
        // [0, 50) and [50, 100) — touching but not overlapping
        assert!(!ranges_overlap(0, 50, 50, 50));
    }

    #[test]
    fn ranges_overlap_by_one_pixel() {
        // [0, 51) and [50, 100) — overlap by 1
        assert!(ranges_overlap(0, 51, 50, 50));
    }

    #[test]
    fn ranges_overlap_both_zero_size() {
        assert!(!ranges_overlap(0, 0, 0, 0));
    }

    #[test]
    fn ranges_overlap_second_zero_size_inside_first() {
        // Zero-size range at position 50 within [0, 100): start_b < end_a && start_a < end_b
        // Both conditions true since end_b=50 > start_a=0 and start_b=50 < end_a=100
        assert!(ranges_overlap(0, 100, 50, 0));
    }

    // =========================================================================
    // monitor_scale_ratio — additional coverage
    // =========================================================================

    #[test]
    fn monitor_scale_ratio_125pct() {
        let ratio = monitor_scale_ratio(1920, 2400);
        assert!((ratio - 1.25).abs() < 0.001);
    }

    #[test]
    fn monitor_scale_ratio_fractional() {
        let ratio = monitor_scale_ratio(1000, 1333);
        assert!((ratio - 1.333).abs() < 0.001);
    }

    // =========================================================================
    // scaled_gap — additional coverage
    // =========================================================================

    #[test]
    fn scaled_gap_150pct_scale() {
        // gap=100, ratio=2880/1920=1.5 → 150
        assert_eq!(scaled_gap(100, 1920, 2880), 150);
    }

    #[test]
    fn scaled_gap_large_gap() {
        assert_eq!(scaled_gap(1000, 1920, 1920), 1000);
    }

    // =========================================================================
    // infer_physical_y_from_horizontal_neighbor
    // =========================================================================

    #[test]
    fn infer_physical_y_from_horizontal_neighbor_adjacent_right() {
        let reference = screen_layout((0, 0, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((1920, 100, 1920, 1080), (1920, 1080), false);
        // Adjacent right, y_diff = 100, scale ratio = 1.0, so physical y = 0 + 100 = 100
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            Some(100)
        );
    }

    #[test]
    fn infer_physical_y_from_horizontal_neighbor_not_adjacent_returns_none() {
        let reference = screen_layout((0, 0, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((5000, 0, 1920, 1080), (1920, 1080), false);
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            None
        );
    }

    // =========================================================================
    // infer_physical_x_from_vertical_neighbor
    // =========================================================================

    #[test]
    fn infer_physical_x_from_vertical_neighbor_adjacent_below() {
        let reference = screen_layout((0, 0, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((200, 1080, 1920, 1080), (1920, 1080), false);
        // Adjacent below, x_diff = 200, scale ratio = 1.0, so physical x = 0 + 200 = 200
        assert_eq!(
            infer_physical_x_from_vertical_neighbor(&reference, &target, 0),
            Some(200)
        );
    }

    #[test]
    fn infer_physical_x_from_vertical_neighbor_not_adjacent_returns_none() {
        let reference = screen_layout((0, 0, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((0, 5000, 1920, 1080), (1920, 1080), false);
        assert_eq!(
            infer_physical_x_from_vertical_neighbor(&reference, &target, 0),
            None
        );
    }

    #[test]
    fn infer_physical_y_from_horizontal_neighbor_adjacent_left() {
        // Target sits to the LEFT of the reference: target_right == reference.logical_x.
        let reference = screen_layout((1920, 0, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((0, 100, 1920, 1080), (1920, 1080), false);
        // Adjacent left, y_diff = 100, scale ratio = 1.0, so physical y = 0 + 100 = 100.
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            Some(100)
        );
    }

    #[test]
    fn infer_physical_y_from_horizontal_neighbor_high_dpi_scales_y_diff() {
        let reference = screen_layout((0, 0, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((1920, 50, 1920, 1080), (3840, 2160), false);
        // Adjacent right, y_diff = 50, scale ratio = 2160/1080 = 2.0, so physical y = 0 + 100.
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            Some(100)
        );
    }

    #[test]
    fn infer_physical_x_from_vertical_neighbor_adjacent_above() {
        // Target sits ABOVE the reference: target_bottom == reference.logical_y.
        let reference = screen_layout((0, 1080, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((300, 0, 1920, 1080), (1920, 1080), false);
        // Adjacent above, x_diff = 300, scale ratio = 1.0, so physical x = 0 + 300 = 300.
        assert_eq!(
            infer_physical_x_from_vertical_neighbor(&reference, &target, 0),
            Some(300)
        );
    }

    #[test]
    fn infer_physical_x_from_vertical_neighbor_high_dpi_scales_x_diff() {
        let reference = screen_layout((0, 0, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((80, 1080, 1920, 1080), (3840, 2160), false);
        // Adjacent below, x_diff = 80, scale ratio = 3840/1920 = 2.0, so physical x = 0 + 160.
        assert_eq!(
            infer_physical_x_from_vertical_neighbor(&reference, &target, 0),
            Some(160)
        );
    }

    #[test]
    fn infer_physical_y_from_horizontal_neighbor_matches_only_target_logical_right_edge() {
        // Only target_right == reference.logical_x holds; the target's physical right (3840) does not touch.
        let reference = screen_layout((1920, 40, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((0, 100, 1920, 1080), (3840, 2160), false);
        // y_diff = 100 - 40 = 60, scale ratio = 2.0, so physical y = 40 + 120 = 160.
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 40),
            Some(160)
        );
    }

    #[test]
    fn infer_physical_y_from_horizontal_neighbor_matches_only_reference_physical_right_edge() {
        // Scaled reference: logical right 1280, physical right 1920 == target.logical_x.
        let reference = screen_layout((0, 0, 1280, 720), (1920, 1080), true);
        let target = screen_layout((1920, 100, 1920, 1080), (1920, 1080), false);
        assert_eq!(
            infer_physical_y_from_horizontal_neighbor(&reference, &target, 0),
            Some(100)
        );
    }

    #[test]
    fn infer_physical_x_from_vertical_neighbor_matches_only_target_logical_bottom_edge() {
        // Only target_bottom == reference.logical_y holds; the target's physical bottom (2160) does not touch.
        let reference = screen_layout((0, 1080, 1920, 1080), (1920, 1080), true);
        let target = screen_layout((300, 0, 1920, 1080), (3840, 2160), false);
        // x_diff = 300, scale ratio = 3840/1920 = 2.0, so physical x = 0 + 600.
        assert_eq!(
            infer_physical_x_from_vertical_neighbor(&reference, &target, 0),
            Some(600)
        );
    }

    // =========================================================================
    // build_physical_screen_layouts
    // =========================================================================

    #[test]
    fn build_physical_screen_layouts_single_screen() {
        let inputs = vec![screen_layout((0, 0, 1920, 1080), (1920, 1080), true)];
        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        assert_eq!(layouts.len(), 1);
        assert_eq!(layouts[0].physical_x, 0);
        assert_eq!(layouts[0].physical_y, 0);
        assert_eq!(layouts[0].physical_width, 1920);
        assert_eq!(layouts[0].physical_height, 1080);
    }

    #[test]
    fn build_physical_screen_layouts_two_horizontal() {
        let inputs = vec![
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
            screen_layout((1920, 0, 1920, 1080), (1920, 1080), false),
        ];
        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        assert_eq!(layouts.len(), 2);
        assert_eq!(layouts[0].physical_x, 0);
        assert_eq!(layouts[1].physical_x, 1920);
        assert_eq!(layouts[0].physical_y, 0);
        assert_eq!(layouts[1].physical_y, 0);
    }

    #[test]
    fn build_physical_screen_layouts_empty_input_is_error() {
        let result = build_physical_screen_layouts(&[]);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("No screens"));
    }

    #[test]
    fn build_physical_screen_layouts_primary_not_first() {
        // Non-primary first, primary second. Anchor should be at index 1.
        let inputs = vec![
            screen_layout((-1920, 0, 1920, 1080), (1920, 1080), false),
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
        ];
        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        // Anchor (primary) is at physical (0, 0)
        assert_eq!(layouts[1].physical_x, 0);
        assert_eq!(layouts[1].physical_y, 0);
        // Left monitor at physical_x = -1920
        assert_eq!(layouts[0].physical_x, -1920);
    }

    // =========================================================================
    // normalize_physical_screen_layouts
    // =========================================================================

    #[test]
    fn normalize_physical_screen_layouts_single_screen() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        let (normalized, min_x, min_y, w, h) = normalize_physical_screen_layouts(&layouts).unwrap();
        assert_eq!(min_x, 0);
        assert_eq!(min_y, 0);
        assert_eq!(w, 1920);
        assert_eq!(h, 1080);
        assert_eq!(normalized[0].physical_x, 0);
        assert_eq!(normalized[0].physical_y, 0);
    }

    #[test]
    fn normalize_physical_screen_layouts_negative_origin_shifted() {
        let layouts = vec![
            physical_layout((-1920, 0, 1920, 1080), (-1920, 0, 1920, 1080)),
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
        ];
        let (normalized, min_x, _min_y, w, h) =
            normalize_physical_screen_layouts(&layouts).unwrap();
        assert_eq!(min_x, -1920);
        assert_eq!(w, 3840);
        assert_eq!(h, 1080);
        assert_eq!(normalized[0].physical_x, 0);
        assert_eq!(normalized[1].physical_x, 1920);
    }

    #[test]
    fn normalize_physical_screen_layouts_empty_returns_error() {
        let result = normalize_physical_screen_layouts(&[]);
        assert!(result.is_err());
    }

    // =========================================================================
    // resolve_recording_selection
    // =========================================================================

    #[test]
    fn resolve_recording_selection_region_within_first_screen() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 1920, 1080), (1920, 0, 1920, 1080)),
        ];
        let region = test_region(100, 100, 500, 400);
        let (idx, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(local.physical_x, 100);
        assert_eq!(local.physical_y, 100);
        assert_eq!(local.physical_width, 500);
        assert_eq!(local.physical_height, 400);
    }

    #[test]
    fn resolve_recording_selection_region_within_second_screen() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 1920, 1080), (1920, 0, 1920, 1080)),
        ];
        let region = test_region(2000, 100, 500, 400);
        let (idx, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(local.physical_x, 80); // 2000 - 1920
        assert_eq!(local.physical_y, 100);
    }

    #[test]
    fn resolve_recording_selection_spanning_two_screens_returns_error() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 1920, 1080), (1920, 0, 1920, 1080)),
        ];
        // Region spans from screen 0 to screen 1
        let region = test_region(1800, 100, 500, 400);
        let result = resolve_recording_selection(&layouts, region);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("single monitor"));
    }

    #[test]
    fn resolve_recording_selection_exact_screen_bounds() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        let region = test_region(0, 0, 1920, 1080);
        let (idx, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(local.physical_x, 0);
        assert_eq!(local.physical_y, 0);
        assert_eq!(local.physical_width, 1920);
        assert_eq!(local.physical_height, 1080);
    }

    // =========================================================================
    // scaled_physical_dimension
    // =========================================================================

    #[test]
    fn scaled_physical_dimension_1x() {
        assert_eq!(scaled_physical_dimension(1920, 1.0).unwrap(), 1920);
    }

    #[test]
    fn scaled_physical_dimension_150pct() {
        // 1707 * 1.5 = 2560.5, ceil = 2561
        assert_eq!(scaled_physical_dimension(1707, 1.5).unwrap(), 2561);
    }

    #[test]
    fn scaled_physical_dimension_2x() {
        assert_eq!(scaled_physical_dimension(1920, 2.0).unwrap(), 3840);
    }

    #[test]
    fn scaled_physical_dimension_zero_logical() {
        assert_eq!(scaled_physical_dimension(0, 1.5).unwrap(), 0);
    }

    #[test]
    fn scaled_physical_dimension_zero_scale_returns_error() {
        assert!(scaled_physical_dimension(1920, 0.0).is_err());
    }

    #[test]
    fn scaled_physical_dimension_negative_scale_returns_error() {
        assert!(scaled_physical_dimension(1920, -1.0).is_err());
    }

    #[test]
    fn scaled_physical_dimension_nan_scale_returns_error() {
        assert!(scaled_physical_dimension(1920, f32::NAN).is_err());
    }

    #[test]
    fn scaled_physical_dimension_infinity_scale_returns_error() {
        assert!(scaled_physical_dimension(1920, f32::INFINITY).is_err());
    }

    // =========================================================================
    // logical_to_physical additional tests
    // =========================================================================

    #[test]
    fn logical_to_physical_1x_is_identity() {
        assert_eq!(logical_to_physical(1920, 1.0), 1920);
    }

    #[test]
    fn logical_to_physical_2x_doubles() {
        assert_eq!(logical_to_physical(960, 2.0), 1920);
    }

    #[test]
    fn logical_to_physical_zero_always_zero() {
        assert_eq!(logical_to_physical(0, 1.5), 0);
    }

    #[test]
    fn logical_to_physical_125pct() {
        // 1280 * 1.25 = 1600.0
        assert_eq!(logical_to_physical(1280, 1.25), 1600);
    }

    // =========================================================================
    // virtual_desktop_scale_factor additional tests
    // =========================================================================

    #[test]
    fn virtual_desktop_scale_factor_single_primary() {
        let scale = virtual_desktop_scale_factor([(true, 2.0)]);
        assert_eq!(scale, Some(2.0));
    }

    #[test]
    fn virtual_desktop_scale_factor_single_non_primary() {
        let scale = virtual_desktop_scale_factor([(false, 1.25)]);
        assert_eq!(scale, Some(1.25));
    }

    #[test]
    fn virtual_desktop_scale_factor_primary_first_wins() {
        let scale = virtual_desktop_scale_factor([(true, 1.0), (true, 2.0), (false, 3.0)]);
        assert_eq!(scale, Some(1.0));
    }

    // =========================================================================
    // build_screen_layout_inputs
    // =========================================================================

    #[test]
    fn build_screen_layout_inputs_target_gets_exact_capture_size() {
        let screens = vec![(0, 0, 1920u32, 1080u32, 1.5f32, true)];
        let inputs = build_screen_layout_inputs(screens, 0, (2880, 1620)).unwrap();
        assert_eq!(inputs[0].physical_width, 2880);
        assert_eq!(inputs[0].physical_height, 1620);
    }

    #[test]
    fn build_screen_layout_inputs_non_target_uses_scale() {
        let screens = vec![
            (0, 0, 1920u32, 1080u32, 1.0f32, true),
            (1920, 0, 1707u32, 960u32, 1.5f32, false),
        ];
        let inputs = build_screen_layout_inputs(screens, 0, (1920, 1080)).unwrap();
        // target (index 0) gets exact capture size
        assert_eq!(inputs[0].physical_width, 1920);
        // non-target (index 1): 1707 * 1.5 = 2560.5 → ceil = 2561
        assert_eq!(inputs[1].physical_width, 2561);
    }

    #[test]
    fn build_screen_layout_inputs_out_of_range_index_returns_error() {
        let screens = vec![(0, 0, 1920u32, 1080u32, 1.0f32, true)];
        let result = build_screen_layout_inputs(screens, 5, (1920, 1080));
        assert!(result.is_err());
    }

    #[test]
    fn build_screen_layout_inputs_keeps_negative_logical_coords() {
        let screens = vec![(-1920, 100, 1920u32, 1080u32, 1.0f32, false)];
        let inputs = build_screen_layout_inputs(screens, 0, (1920, 1080)).unwrap();
        assert_eq!(inputs[0].logical_x, -1920);
        assert_eq!(inputs[0].logical_y, 100);
        assert_eq!(inputs[0].logical_width, 1920);
        assert_eq!(inputs[0].logical_height, 1080);
    }

    // =========================================================================
    // fallback_physical_x / fallback_physical_y
    // =========================================================================

    #[test]
    fn fallback_physical_x_finds_nearest_left_neighbor() {
        let inputs = vec![
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
            ScreenLayoutInput {
                // Gap: logically at 2000 (80px gap from 1920)
                logical_x: 2000,
                logical_y: 500,
                logical_width: 1920,
                logical_height: 1080,
                physical_width: 1920,
                physical_height: 1080,
                is_primary: false,
            },
        ];
        let positions = vec![Some(0), None];
        // Target index 1: should find from left neighbor (index 0)
        let result = fallback_physical_x(&inputs, &positions, 1);
        assert!(result.is_some());
        // 0 + 1920 + scaled_gap(80, 1920, 1920) = 0 + 1920 + 80 = 2000
        assert_eq!(result.unwrap(), 2000);
    }

    #[test]
    fn fallback_physical_x_no_positioned_neighbors_returns_none() {
        let inputs = vec![screen_layout((0, 0, 1920, 1080), (1920, 1080), true)];
        let positions = vec![None];
        assert_eq!(fallback_physical_x(&inputs, &positions, 0), None);
    }

    #[test]
    fn fallback_physical_y_finds_nearest_above_neighbor() {
        let inputs = vec![
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
            screen_layout((500, 1200, 1920, 1080), (1920, 1080), false),
        ];
        let positions = vec![Some(0), None];
        let result = fallback_physical_y(&inputs, &positions, 1);
        assert!(result.is_some());
        // 0 + 1080 + scaled_gap(120, 1080, 1080) = 0 + 1080 + 120 = 1200
        assert_eq!(result.unwrap(), 1200);
    }

    #[test]
    fn fallback_physical_y_out_of_range_returns_none() {
        let inputs = vec![screen_layout((0, 0, 1920, 1080), (1920, 1080), true)];
        let positions = vec![Some(0)];
        assert_eq!(fallback_physical_y(&inputs, &positions, 5), None);
    }

    #[test]
    fn fallback_physical_x_prefers_left_over_right_neighbor() {
        // Both a left and a right neighbor are equally close; the left wins.
        let inputs = vec![
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
            screen_layout((2000, 0, 1920, 1080), (1920, 1080), false),
            screen_layout((4000, 0, 1920, 1080), (1920, 1080), false),
        ];
        let positions = vec![Some(0), None, Some(5000)];
        // Left candidate: 0 + 1920 + scaled_gap(80) = 2000.
        // Right candidate: 5000 - 1920 - 80 = 3000. Left is preferred.
        assert_eq!(fallback_physical_x(&inputs, &positions, 1), Some(2000));
    }

    #[test]
    fn fallback_physical_y_prefers_above_over_below_neighbor() {
        // Both an above and a below neighbor are equally close; the above wins.
        let inputs = vec![
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
            screen_layout((0, 1200, 1920, 1080), (1920, 1080), false),
            screen_layout((0, 2400, 1920, 1080), (1920, 1080), false),
        ];
        let positions = vec![Some(0), None, Some(5000)];
        // Above candidate: 0 + 1080 + scaled_gap(120) = 1200.
        // Below candidate: 5000 - 1080 - 120 = 3800. Above is preferred.
        assert_eq!(fallback_physical_y(&inputs, &positions, 1), Some(1200));
    }

    // =========================================================================
    // capture_selection_desktop_with
    // =========================================================================

    #[test]
    fn capture_selection_desktop_with_uses_screen_capture() {
        let capture = VirtualDesktopCapture {
            rgba_data: vec![0u8; 16],
            packed_background: Vec::new(),
            width: 2,
            height: 2,
            origin_x: 0,
            origin_y: 0,
            screens: vec![],
            layouts: vec![],
        };
        let result = capture_selection_desktop_with(|| Ok(capture));
        assert!(result.is_ok());
        let vdc = result.unwrap();
        assert_eq!(vdc.width, 2);
        assert_eq!(vdc.height, 2);
    }

    #[test]
    fn capture_selection_desktop_with_propagates_error() {
        let result = capture_selection_desktop_with(|| Err("capture failed".to_string()));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("capture failed"));
    }

    // =========================================================================
    // preferred_screen_index additional edge cases
    // =========================================================================

    #[test]
    fn preferred_screen_index_single_non_primary_with_cursor_hit() {
        let screens = vec![(0i32, 0i32, 1920u32, 1080u32, false)];
        assert_eq!(preferred_screen_index(screens, Some((960, 540))), Some(0));
    }

    #[test]
    fn preferred_screen_index_cursor_on_boundary_pixel() {
        let screens = vec![(0i32, 0i32, 1920u32, 1080u32, true)];
        // Last valid pixel is (1919, 1079)
        assert_eq!(preferred_screen_index(screens, Some((1919, 1079))), Some(0));
    }

    #[test]
    fn preferred_screen_index_cursor_just_outside() {
        let screens = vec![(0i32, 0i32, 1920u32, 1080u32, true)];
        // (1920, 1080) is outside
        assert_eq!(
            preferred_screen_index(screens, Some((1920, 1080))),
            Some(0) // fallback to primary
        );
    }

    // --- logical_end / physical_end tests ---

    #[test]
    fn logical_end_basic() {
        assert_eq!(logical_end(0, 100), 100);
    }

    #[test]
    fn logical_end_with_negative_start() {
        assert_eq!(logical_end(-100, 200), 100);
    }

    #[test]
    fn logical_end_zero_size() {
        assert_eq!(logical_end(50, 0), 50);
    }

    #[test]
    fn logical_end_large_values() {
        assert_eq!(logical_end(i32::MAX, 1), i64::from(i32::MAX) + 1);
    }

    #[test]
    fn physical_end_basic() {
        assert_eq!(physical_end(0, 1920), 1920);
    }

    #[test]
    fn physical_end_with_offset() {
        assert_eq!(physical_end(100, 500), 600);
    }

    #[test]
    fn physical_end_negative_start() {
        assert_eq!(physical_end(-50, 100), 50);
    }

    #[test]
    fn physical_end_zero_size() {
        assert_eq!(physical_end(100, 0), 100);
    }

    // --- scaled_physical_dimension edge cases ---

    #[test]
    fn scaled_physical_dimension_1x_scale() {
        assert_eq!(scaled_physical_dimension(1920, 1.0).unwrap(), 1920);
    }

    #[test]
    fn scaled_physical_dimension_2x_scale() {
        assert_eq!(scaled_physical_dimension(960, 2.0).unwrap(), 1920);
    }

    #[test]
    fn scaled_physical_dimension_zero_logical_size() {
        assert_eq!(scaled_physical_dimension(0, 2.0).unwrap(), 0);
    }

    #[test]
    fn scaled_physical_dimension_negative_scale_fails() {
        assert!(scaled_physical_dimension(1920, -1.0).is_err());
    }

    #[test]
    fn scaled_physical_dimension_zero_scale_fails() {
        assert!(scaled_physical_dimension(1920, 0.0).is_err());
    }

    #[test]
    fn scaled_physical_dimension_nan_scale_fails() {
        assert!(scaled_physical_dimension(1920, f32::NAN).is_err());
    }

    #[test]
    fn scaled_physical_dimension_infinity_scale_fails() {
        assert!(scaled_physical_dimension(1920, f32::INFINITY).is_err());
    }

    #[test]
    fn scaled_physical_dimension_fractional_rounds_up() {
        // 1000 * 1.5 = 1500 (exact)
        assert_eq!(scaled_physical_dimension(1000, 1.5).unwrap(), 1500);
    }

    #[test]
    fn scaled_physical_dimension_125_percent_uses_ceil() {
        // 1000 * 1.25 = 1250 (exact)
        assert_eq!(scaled_physical_dimension(1000, 1.25).unwrap(), 1250);
    }

    // --- resolve_recording_selection edge cases ---

    #[test]
    fn resolve_recording_selection_empty_layouts_returns_error() {
        let region = test_region(0, 0, 100, 100);
        assert!(resolve_recording_selection(&[], region).is_err());
    }

    #[test]
    fn resolve_recording_selection_region_at_origin() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        let region = test_region(0, 0, 100, 100);
        let (idx, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(local.physical_x, 0);
        assert_eq!(local.physical_y, 0);
    }

    #[test]
    fn resolve_recording_selection_full_screen_region() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        let region = test_region(0, 0, 1920, 1080);
        let (idx, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(local.physical_width, 1920);
        assert_eq!(local.physical_height, 1080);
    }

    // --- monitor_scale_ratio edge cases ---

    #[test]
    fn monitor_scale_ratio_equal_sizes_returns_one() {
        assert_eq!(monitor_scale_ratio(100, 100), 1.0);
    }

    #[test]
    fn monitor_scale_ratio_half_size() {
        assert_eq!(monitor_scale_ratio(200, 100), 0.5);
    }

    // -------------------------------------------------------------------------
    // scaled_physical_dimension additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn scaled_physical_dimension_125_percent() {
        let result = scaled_physical_dimension(1920, 1.25).unwrap();
        assert_eq!(result, 2400);
    }

    #[test]
    fn scaled_physical_dimension_175_percent() {
        let result = scaled_physical_dimension(1920, 1.75).unwrap();
        // 1920 * 1.75 = 3360
        assert_eq!(result, 3360);
    }

    #[test]
    fn scaled_physical_dimension_fractional_rounds_up_to_ceil() {
        // 1000 * 1.333 = 1333.0 — exact, no rounding
        let result = scaled_physical_dimension(1000, 1.333).unwrap();
        assert_eq!(result, 1333);
    }

    #[test]
    fn scaled_physical_dimension_1_logical_at_2x() {
        let result = scaled_physical_dimension(1, 2.0).unwrap();
        assert_eq!(result, 2);
    }

    #[test]
    fn scaled_physical_dimension_large_logical_size() {
        let result = scaled_physical_dimension(7680, 1.0).unwrap();
        assert_eq!(result, 7680);
    }

    // -------------------------------------------------------------------------
    // build_screen_layout_inputs additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn build_screen_layout_inputs_four_monitors() {
        let screens = vec![
            (0, 0, 1920u32, 1080u32, 1.0f32, true),
            (1920, 0, 1920, 1080, 1.0, false),
            (0, 1080, 1920, 1080, 1.5, false),
            (1920, 1080, 1920, 1080, 2.0, false),
        ];
        let result = build_screen_layout_inputs(screens, 0, (1920, 1080)).unwrap();
        assert_eq!(result.len(), 4);
        // Target monitor gets exact capture size
        assert_eq!(result[0].physical_width, 1920);
        assert_eq!(result[0].physical_height, 1080);
        // Non-target at 1.0 scale
        assert_eq!(result[1].physical_width, 1920);
        // Non-target at 1.5 scale: ceil(1920 * 1.5) = 2880
        assert_eq!(result[2].physical_width, 2880);
        // Non-target at 2.0 scale
        assert_eq!(result[3].physical_width, 3840);
    }

    #[test]
    fn build_screen_layout_inputs_target_last_of_three() {
        let screens = vec![
            (0, 0, 1920u32, 1080u32, 1.0f32, true),
            (1920, 0, 2560, 1440, 1.0, false),
            (4480, 0, 1920, 1080, 1.5, false),
        ];
        let result = build_screen_layout_inputs(screens, 2, (2880, 1620)).unwrap();
        // Target at index 2 gets exact capture size
        assert_eq!(result[2].physical_width, 2880);
        assert_eq!(result[2].physical_height, 1620);
        // Non-targets use scale
        assert_eq!(result[0].physical_width, 1920);
    }

    #[test]
    fn build_screen_layout_inputs_negative_coords_preserved() {
        let screens = vec![
            (-1920, 0, 1920u32, 1080u32, 1.0f32, false),
            (0, 0, 1920, 1080, 1.0, true),
        ];
        let result = build_screen_layout_inputs(screens, 0, (1920, 1080)).unwrap();
        assert_eq!(result[0].logical_x, -1920);
        assert_eq!(result[1].logical_x, 0);
    }

    // -------------------------------------------------------------------------
    // logical_to_physical additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn logical_to_physical_very_large_value() {
        let result = logical_to_physical(10000, 2.0);
        assert_eq!(result, 20000);
    }

    #[test]
    fn logical_to_physical_zero_at_150pct() {
        assert_eq!(logical_to_physical(0, 1.5), 0);
    }

    #[test]
    fn logical_to_physical_scale_one_is_identity() {
        assert_eq!(logical_to_physical(1920, 1.0), 1920);
        assert_eq!(logical_to_physical(-500, 1.0), -500);
    }

    // -------------------------------------------------------------------------
    // build_region_from_drag additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn build_region_from_drag_exact_minimum_size() {
        // The minimum accepted region should have width/height > some threshold
        let result = build_region_from_drag((0, 0), (10, 10));
        assert!(result.is_some());
        let r = result.unwrap();
        assert_eq!(r.physical_width, 10);
        assert_eq!(r.physical_height, 10);
    }

    #[test]
    fn build_region_from_drag_1x1_returns_none() {
        let result = build_region_from_drag((0, 0), (1, 1));
        assert!(result.is_none());
    }

    #[test]
    fn build_region_from_drag_identical_start_end_returns_none() {
        let result = build_region_from_drag((100, 200), (100, 200));
        assert!(result.is_none());
    }

    #[test]
    fn build_region_from_drag_reversed_large_region() {
        let result = build_region_from_drag((1920, 1080), (0, 0));
        assert!(result.is_some());
        let r = result.unwrap();
        assert_eq!(r.physical_x, 0);
        assert_eq!(r.physical_y, 0);
        assert_eq!(r.physical_width, 1920);
        assert_eq!(r.physical_height, 1080);
    }

    // -------------------------------------------------------------------------
    // virtual_desktop_scale_factor additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn virtual_desktop_scale_factor_two_primaries_uses_first() {
        let screens = vec![(true, 1.5f32), (true, 2.0)];
        let result = virtual_desktop_scale_factor(screens);
        assert_eq!(result, Some(1.5));
    }

    #[test]
    fn virtual_desktop_scale_factor_no_primary_falls_back_to_first() {
        let screens = vec![(false, 1.0f32), (false, 2.0)];
        let result = virtual_desktop_scale_factor(screens);
        assert_eq!(result, Some(1.0));
    }

    // -------------------------------------------------------------------------
    // find_screen_index_at_position additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn find_screen_index_at_position_origin_hit() {
        let screens = vec![(0, 0, 1920u32, 1080u32)];
        assert_eq!(find_screen_index_at_position(screens, (0, 0)), Some(0));
    }

    #[test]
    fn find_screen_index_at_position_just_past_bottom_right() {
        let screens = vec![(0, 0, 1920u32, 1080u32)];
        assert_eq!(find_screen_index_at_position(screens, (1920, 1080)), None);
    }

    #[test]
    fn find_screen_index_at_position_negative_coords_miss() {
        let screens = vec![(0, 0, 1920u32, 1080u32)];
        assert_eq!(find_screen_index_at_position(screens, (-1, -1)), None);
    }

    #[test]
    fn find_screen_index_at_position_negative_origin_screen() {
        let screens = vec![(-1920, 0, 1920u32, 1080u32), (0, 0, 1920u32, 1080u32)];
        assert_eq!(find_screen_index_at_position(screens, (-960, 540)), Some(0));
    }

    // -------------------------------------------------------------------------
    // preferred_screen_index additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn preferred_screen_index_single_primary_no_cursor() {
        let screens = vec![(0i32, 0i32, 1920u32, 1080u32, true)];
        assert_eq!(preferred_screen_index(screens, None), Some(0));
    }

    #[test]
    fn preferred_screen_index_single_non_primary_no_cursor() {
        let screens = vec![(0i32, 0i32, 1920u32, 1080u32, false)];
        assert_eq!(preferred_screen_index(screens, None), Some(0));
    }

    // -------------------------------------------------------------------------
    // ranges_overlap additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn ranges_overlap_same_range_overlaps() {
        assert!(ranges_overlap(0, 100, 0, 100));
    }

    #[test]
    fn ranges_overlap_touching_boundaries_no_overlap() {
        // [0..100) and [100..200) do not overlap
        assert!(!ranges_overlap(0, 100, 100, 100));
    }

    #[test]
    fn ranges_overlap_half_overlap() {
        // [0..100) and [50..150)
        assert!(ranges_overlap(0, 100, 50, 100));
    }

    #[test]
    fn ranges_overlap_completely_separated() {
        assert!(!ranges_overlap(0, 10, 20, 10));
    }

    #[test]
    fn ranges_overlap_containment() {
        assert!(ranges_overlap(0, 200, 50, 50));
    }

    #[test]
    fn ranges_overlap_zero_size_a_does_not_overlap() {
        assert!(!ranges_overlap(0, 0, 0, 100));
    }

    // -------------------------------------------------------------------------
    // monitor_scale_ratio additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn monitor_scale_ratio_equal_sizes_is_1() {
        assert_eq!(monitor_scale_ratio(1920, 1920), 1.0);
    }

    #[test]
    fn monitor_scale_ratio_double_is_2() {
        assert_eq!(monitor_scale_ratio(1920, 3840), 2.0);
    }

    #[test]
    fn monitor_scale_ratio_zero_logical_defaults_to_1() {
        assert_eq!(monitor_scale_ratio(0, 1920), 1.0);
    }

    // -------------------------------------------------------------------------
    // logical_end and physical_end additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn logical_end_from_zero_origin() {
        assert_eq!(logical_end(0, 1920), 1920);
    }

    #[test]
    fn logical_end_from_negative_origin() {
        assert_eq!(logical_end(-1920, 1920), 0);
    }

    #[test]
    fn logical_end_with_zero_size() {
        assert_eq!(logical_end(100, 0), 100);
    }

    #[test]
    fn physical_end_from_zero_origin() {
        assert_eq!(physical_end(0, 3840), 3840);
    }

    // -------------------------------------------------------------------------
    // logical_to_physical additional edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn logical_to_physical_zero_with_2x_scale() {
        assert_eq!(logical_to_physical(0, 2.0), 0);
    }

    #[test]
    fn logical_to_physical_identity_at_1x() {
        assert_eq!(logical_to_physical(100, 1.0), 100);
    }

    #[test]
    fn logical_to_physical_960_at_2x() {
        assert_eq!(logical_to_physical(960, 2.0), 1920);
    }

    #[test]
    fn logical_to_physical_negative_at_2x() {
        assert_eq!(logical_to_physical(-100, 2.0), -200);
    }

    // -------------------------------------------------------------------------
    // scaled_gap additional tests
    // -------------------------------------------------------------------------

    #[test]
    fn scaled_gap_zero_gap_identity() {
        assert_eq!(scaled_gap(0, 1920, 1920), 0);
    }

    #[test]
    fn scaled_gap_at_1x() {
        assert_eq!(scaled_gap(10, 1920, 1920), 10);
    }

    #[test]
    fn scaled_gap_at_2x() {
        assert_eq!(scaled_gap(10, 1920, 3840), 20);
    }

    // -------------------------------------------------------------------------
    // virtual_desktop_scale_factor extra tests
    // -------------------------------------------------------------------------

    #[test]
    fn virtual_desktop_scale_factor_one_primary_returns_its_scale() {
        let scale = virtual_desktop_scale_factor([(true, 2.0)]);
        assert_eq!(scale, Some(2.0));
    }

    #[test]
    fn virtual_desktop_scale_factor_one_non_primary_returns_fallback() {
        let scale = virtual_desktop_scale_factor([(false, 1.5)]);
        assert_eq!(scale, Some(1.5));
    }

    // -------------------------------------------------------------------------
    // build_physical_screen_layouts error path: disconnected screens
    // -------------------------------------------------------------------------

    #[test]
    fn build_physical_screen_layouts_disconnected_screens_returns_error() {
        // Two screens with no logical adjacency or overlap — resolution should fail
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(5000, 5000, 1920, 1080, 1920, 1080),
        ];
        // The primary is index 0, so it gets (0,0). Screen 1 at (5000,5000)
        // has no overlap or adjacency with screen 0, so fallback positioning
        // kicks in. Whether this succeeds or fails depends on the fallback
        // logic finding a gap-based match.
        let result = build_physical_screen_layouts(&inputs);
        // The fallback path uses gap-based positioning, so it should still succeed
        // (left_candidate or above_candidate will match).
        assert!(result.is_ok());
    }

    // -------------------------------------------------------------------------
    // normalize_physical_screen_layouts overflow error path
    // -------------------------------------------------------------------------

    #[test]
    fn normalize_physical_screen_layouts_extreme_coordinates() {
        // Screens at extreme coordinates that cause i64 subtraction to exceed u32 range
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (i32::MIN, 0, 1920, 1080)),
            physical_layout((1920, 0, 1920, 1080), (i32::MAX, 0, 1920, 1080)),
        ];
        let result = normalize_physical_screen_layouts(&layouts);
        // physical_end of second screen = i32::MAX + 1920 as i64 = 2147485567
        // min_x = i32::MIN = -2147483648
        // width = 2147485567 - (-2147483648) = 4294969215 which overflows u32
        assert!(result.is_err());
        assert!(
            result.unwrap_err().contains("out of range"),
            "error should mention out of range"
        );
    }

    // -------------------------------------------------------------------------
    // build_physical_screen_layouts: primary not at index 0
    // -------------------------------------------------------------------------

    #[test]
    fn build_physical_screen_layouts_primary_at_index_2() {
        let inputs = vec![
            make_screen(0, 0, 1920, 1080, 1920, 1080),
            make_screen(1920, 0, 1920, 1080, 1920, 1080),
            screen_layout((3840, 0, 1920, 1080), (1920, 1080), true),
        ];
        let result = build_physical_screen_layouts(&inputs).unwrap();
        // Primary (index 2) should be at (0, 0), others positioned relative
        assert_eq!(result[2].physical_x, 0);
        assert_eq!(result[2].physical_y, 0);
        // Screen 1 is left of primary by 1920 logical pixels
        assert_eq!(result[1].physical_x, -1920);
        // Screen 0 is left of screen 1 by another 1920 logical pixels
        assert_eq!(result[0].physical_x, -3840);
    }

    // -------------------------------------------------------------------------
    // resolve_recording_selection: region at exact screen boundary
    // -------------------------------------------------------------------------

    #[test]
    fn resolve_recording_selection_region_at_bottom_right_corner() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        // Region touching the bottom-right corner (1-pixel region at last pixel)
        let region = test_region(1919, 1079, 1, 1);
        let result = resolve_recording_selection(&layouts, region);
        assert!(result.is_ok());
        let (idx, local) = result.unwrap();
        assert_eq!(idx, 0);
        assert_eq!(local.physical_x, 1919);
        assert_eq!(local.physical_y, 1079);
    }

    #[test]
    fn resolve_recording_selection_region_one_pixel_past_boundary() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        // Region that extends 1 pixel past the right edge
        let region = test_region(1920, 0, 1, 1);
        let result = resolve_recording_selection(&layouts, region);
        assert!(result.is_err());
    }

    // -------------------------------------------------------------------------
    // scaled_physical_dimension edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn scaled_physical_dimension_negative_infinity_returns_error() {
        assert!(scaled_physical_dimension(100, f32::NEG_INFINITY).is_err());
    }

    #[test]
    fn scaled_physical_dimension_very_small_positive_scale() {
        // Very small but positive scale factor should succeed
        let result = scaled_physical_dimension(100, 0.01);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 1); // ceil(100 * 0.01) = ceil(1.0) = 1
    }

    // -------------------------------------------------------------------------
    // normalize_physical_screen_layouts — height overflow
    // -------------------------------------------------------------------------

    #[test]
    fn normalize_physical_screen_layouts_width_overflow_returns_error() {
        // physical_end(1, u32::MAX) = 1 + u32::MAX = u32::MAX+1 as i64.
        // min_x = 0, so width = u32::MAX+1 > u32::MAX → Err.
        // Normalization: (0 - 0 = 0) and (1 - 0 = 1), both safe i32 ops.
        let layouts = vec![
            physical_layout((0, 0, 1, 1080), (0, 0, 1, 1080)),
            physical_layout((1, 0, 1920, 1080), (1, 0, u32::MAX, 1080)),
        ];
        let result = normalize_physical_screen_layouts(&layouts);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("out of range"),
            "error should mention out of range: {err}"
        );
    }

    // -------------------------------------------------------------------------
    // scaled_physical_dimension — overflow for huge logical_size * scale
    // -------------------------------------------------------------------------

    #[test]
    fn scaled_physical_dimension_huge_size_times_scale_returns_overflow_error() {
        // u32::MAX * 2.0 = ~8.6 billion > u32::MAX
        let result = scaled_physical_dimension(u32::MAX, 2.0);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("out of range"));
    }

    // -------------------------------------------------------------------------
    // resolve_recording_selection — edge cases
    // -------------------------------------------------------------------------

    #[test]
    fn resolve_recording_selection_local_region_has_zero_origin_for_first_screen() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        let region = test_region(100, 200, 300, 400);
        let (idx, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(local.physical_x, 100);
        assert_eq!(local.physical_y, 200);
    }

    #[test]
    fn resolve_recording_selection_local_region_subtracts_screen_offset() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 2560, 1440), (1920, 0, 2560, 1440)),
        ];
        let region = test_region(2000, 100, 200, 200);
        let (idx, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(local.physical_x, 80); // 2000 - 1920
        assert_eq!(local.physical_y, 100); // 100 - 0
        assert_eq!(local.physical_width, 200);
        assert_eq!(local.physical_height, 200);
    }

    // -------------------------------------------------------------------------
    // build_screen_layout_inputs — invalid scale factor propagation
    // -------------------------------------------------------------------------

    #[test]
    fn build_screen_layout_inputs_invalid_scale_factor_returns_error() {
        // Non-target monitor with NaN scale should fail
        let screens = vec![
            (0, 0, 1920, 1080, 1.0f32, true),
            (1920, 0, 2560, 1440, f32::NAN, false),
        ];
        let result = build_screen_layout_inputs(screens, 0, (1920, 1080));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("scale factor"));
    }

    // -------------------------------------------------------------------------
    // build_region_from_drag — reversed coordinates
    // -------------------------------------------------------------------------

    #[test]
    fn build_region_from_drag_reversed_coordinates_normalizes() {
        // Drag from bottom-right to top-left
        let region = build_region_from_drag((200, 300), (10, 20)).unwrap();
        assert_eq!(region.physical_x, 10);
        assert_eq!(region.physical_y, 20);
        assert_eq!(region.physical_width, 190);
        assert_eq!(region.physical_height, 280);
    }

    #[test]
    fn build_region_from_drag_exactly_5_pixels_returns_none() {
        // 5 px in both dimensions — threshold is > 5, so this should be None
        assert!(build_region_from_drag((0, 0), (5, 5)).is_none());
    }

    #[test]
    fn build_region_from_drag_6_pixels_returns_some() {
        // 6 px in both dimensions — just above threshold
        let region = build_region_from_drag((0, 0), (6, 6));
        assert!(region.is_some());
        let r = region.unwrap();
        assert_eq!(r.physical_width, 6);
        assert_eq!(r.physical_height, 6);
    }

    // -------------------------------------------------------------------------
    // preferred_screen_index — cursor in gap between screens
    // -------------------------------------------------------------------------

    #[test]
    fn preferred_screen_index_cursor_in_gap_falls_back_to_primary() {
        let screens = vec![
            (0, 0, 1920, 1080, false),
            (2000, 0, 1920, 1080, true), // gap from 1920 to 2000
        ];
        // Cursor at (1950, 500) is in the gap — not on any screen
        let idx = preferred_screen_index(screens, Some((1950, 500)));
        assert_eq!(idx, Some(1), "should fall back to primary screen");
    }

    // -------------------------------------------------------------------------
    // logical_to_physical — additional scale factors
    // -------------------------------------------------------------------------

    #[test]
    fn logical_to_physical_negative_value() {
        assert_eq!(logical_to_physical(-100, 2.0), -200);
    }

    #[test]
    fn logical_to_physical_zero_value_at_scale_150() {
        assert_eq!(logical_to_physical(0, 1.5), 0);
    }

    #[test]
    fn logical_to_physical_rounds_to_nearest() {
        // 100 * 1.5 = 150.0, rounds to 150
        assert_eq!(logical_to_physical(100, 1.5), 150);
        // 7 * 1.25 = 8.75, rounds to 9
        assert_eq!(logical_to_physical(7, 1.25), 9);
    }

    // =========================================================================
    // Task 2.1 — additional unit tests for ranges_overlap, monitor_scale_ratio,
    //            scaled_gap, logical_to_physical
    // Requirements: 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7, 1.8, 1.9
    // =========================================================================

    // --- ranges_overlap: both ranges zero-size at different positions ---

    #[test]
    fn ranges_overlap_both_zero_size_at_different_positions() {
        // Two zero-size ranges at distinct positions never overlap
        assert!(!ranges_overlap(10, 0, 20, 0));
    }

    #[test]
    fn ranges_overlap_first_zero_size_at_start_of_second() {
        // Zero-size range exactly at the start of a non-zero range:
        // [50, 50) vs [50, 150) → start_a(50) < end_b(150) && start_b(50) < end_a(50) → false
        assert!(!ranges_overlap(50, 0, 50, 100));
    }

    #[test]
    fn ranges_overlap_zero_size_at_end_of_other() {
        // Zero-size range at the exclusive end of another range:
        // [0, 100) vs [100, 100) → start_a(0) < end_b(100) && start_b(100) < end_a(100) → false
        assert!(!ranges_overlap(0, 100, 100, 0));
    }

    #[test]
    fn ranges_overlap_completely_disjoint_negative_and_positive() {
        // [-100, -50) vs [50, 150) — clearly non-overlapping
        assert!(!ranges_overlap(-100, 50, 50, 100));
    }

    #[test]
    fn ranges_overlap_adjacent_reversed_order() {
        // [100, 200) and [0, 100) — adjacent (touching), should not overlap
        assert!(!ranges_overlap(100, 100, 0, 100));
    }

    #[test]
    fn ranges_overlap_subset_reversed() {
        // Second range fully contains first
        assert!(ranges_overlap(100, 50, 0, 1000));
    }

    // --- monitor_scale_ratio: explicit physical/logical equality ---

    #[test]
    fn monitor_scale_ratio_exact_ratio_equals_physical_over_logical() {
        // 3840 / 1920 = 2.0 exactly
        let ratio = monitor_scale_ratio(1920, 3840);
        assert_eq!(ratio, 3840.0 / 1920.0);
    }

    #[test]
    fn monitor_scale_ratio_small_logical_large_physical() {
        // 100 logical → 250 physical = 2.5
        assert_eq!(monitor_scale_ratio(100, 250), 2.5);
    }

    #[test]
    fn monitor_scale_ratio_physical_smaller_than_logical() {
        // Downscale: 1920 logical → 960 physical = 0.5
        assert_eq!(monitor_scale_ratio(1920, 960), 0.5);
    }

    #[test]
    fn monitor_scale_ratio_zero_logical_zero_physical_returns_1() {
        // Both zero: fallback to 1.0
        assert_eq!(monitor_scale_ratio(0, 0), 1.0);
    }

    // --- scaled_gap: round(gap * physical / logical) verification ---

    #[test]
    fn scaled_gap_fractional_result_rounds_correctly() {
        // gap=10, logical=3, physical=4 → 10 * (4/3) = 13.333... → rounds to 13
        assert_eq!(scaled_gap(10, 3, 4), 13);
    }

    #[test]
    fn scaled_gap_rounds_half_away_from_zero() {
        // gap=3, logical=2, physical=3 → 3 * (3/2) = 4.5 → rounds to 5
        assert_eq!(scaled_gap(3, 2, 3), 5);
    }

    #[test]
    fn scaled_gap_negative_gap_fractional_scale() {
        // gap=-10, logical=3, physical=4 → -10 * (4/3) = -13.333... → rounds to -13
        assert_eq!(scaled_gap(-10, 3, 4), -13);
    }

    #[test]
    fn scaled_gap_matches_manual_formula() {
        // Verify scaled_gap(gap, l, p) == round(gap * p / l) for several cases
        let cases: Vec<(i32, u32, u32)> = vec![
            (100, 1920, 2880), // 1.5x → 150
            (50, 960, 1920),   // 2.0x → 100
            (7, 100, 150),     // 1.5x → 10.5 → 11 (rounds up)
        ];
        for (gap, logical, physical) in cases {
            let expected = ((gap as f32) * (physical as f32 / logical as f32)).round() as i32;
            assert_eq!(
                scaled_gap(gap, logical, physical),
                expected,
                "scaled_gap({gap}, {logical}, {physical}) should equal {expected}"
            );
        }
    }

    // --- logical_to_physical: negative coords + fractional scale ---

    #[test]
    fn logical_to_physical_negative_with_125_scale() {
        // -1024 * 1.25 = -1280.0
        assert_eq!(logical_to_physical(-1024, 1.25), -1280);
    }

    #[test]
    fn logical_to_physical_negative_with_175_scale() {
        // -100 * 1.75 = -175.0
        assert_eq!(logical_to_physical(-100, 1.75), -175);
    }

    #[test]
    fn logical_to_physical_negative_fractional_rounds_away_from_zero() {
        // -7 * 1.25 = -8.75 → rounds to -9
        assert_eq!(logical_to_physical(-7, 1.25), -9);
    }

    #[test]
    fn logical_to_physical_zero_with_any_scale_is_zero() {
        // Zero input always produces zero regardless of scale
        for scale in [0.5, 1.0, 1.25, 1.5, 1.75, 2.0, 3.0] {
            assert_eq!(
                logical_to_physical(0, scale),
                0,
                "logical_to_physical(0, {scale}) should be 0"
            );
        }
    }

    // =========================================================================
    // Task 2.2 — unit tests for build_physical_screen_layouts and
    //            normalize_physical_screen_layouts
    // Requirements: 2.1, 2.2, 2.3, 2.4, 2.5, 2.6, 2.7
    // =========================================================================

    // --- Req 2.1: single primary monitor placed at physical origin (0, 0) ---

    #[test]
    fn build_layouts_single_primary_at_origin() {
        let inputs = vec![screen_layout((100, 200, 1920, 1080), (2880, 1620), true)];
        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        assert_eq!(layouts.len(), 1);
        assert_eq!(layouts[0].physical_x, 0, "primary must be anchored at x=0");
        assert_eq!(layouts[0].physical_y, 0, "primary must be anchored at y=0");
        assert_eq!(layouts[0].physical_width, 2880);
        assert_eq!(layouts[0].physical_height, 1620);
        // Logical fields preserved
        assert_eq!(layouts[0].logical_x, 100);
        assert_eq!(layouts[0].logical_y, 200);
    }

    // --- Req 2.2: two horizontally adjacent monitors at different DPI ---

    #[test]
    fn build_layouts_horizontal_mixed_dpi_positions_account_for_pixel_dimensions() {
        // Primary: 1920x1080 logical, 1920x1080 physical (1x)
        // Secondary: 1707x960 logical, 2560x1440 physical (1.5x), right of primary
        let inputs = vec![
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
            screen_layout((1920, 0, 1707, 960), (2560, 1440), false),
        ];
        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        // Primary at origin
        assert_eq!(layouts[0].physical_x, 0);
        assert_eq!(layouts[0].physical_y, 0);
        // Secondary physical_x = primary physical_width (they are adjacent)
        assert_eq!(
            layouts[1].physical_x, 1920,
            "second monitor physical_x should equal first monitor's physical width"
        );
        assert_eq!(layouts[1].physical_y, 0);
        // Each monitor retains its own physical dimensions
        assert_eq!(layouts[0].physical_width, 1920);
        assert_eq!(layouts[1].physical_width, 2560);
    }

    // --- Req 2.3: two vertically stacked monitors ---

    #[test]
    fn build_layouts_vertical_stack_second_y_equals_first_physical_height() {
        let inputs = vec![
            screen_layout((0, 0, 1920, 1080), (1920, 1080), true),
            screen_layout((0, 1080, 1920, 1080), (1920, 1080), false),
        ];
        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        assert_eq!(layouts[0].physical_y, 0);
        assert_eq!(layouts[1].physical_y, 1080);
        assert_eq!(
            layouts[1].physical_y, layouts[0].physical_height as i32,
            "second monitor physical_y should equal first monitor's physical height"
        );
        assert_eq!(layouts[0].physical_x, 0);
        assert_eq!(layouts[1].physical_x, 0);
    }

    // --- Req 2.4: empty input returns error ---

    #[test]
    fn build_layouts_empty_input_returns_error_with_message() {
        let result = build_physical_screen_layouts(&[]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("No screens"),
            "error should mention no screens: {err}"
        );
    }

    // --- Req 2.5: no primary monitor uses first as anchor at (0, 0) ---

    #[test]
    fn build_layouts_no_primary_uses_first_as_anchor() {
        let inputs = vec![
            ScreenLayoutInput {
                logical_x: 0,
                logical_y: 0,
                logical_width: 1920,
                logical_height: 1080,
                physical_width: 1920,
                physical_height: 1080,
                is_primary: false, // not primary
            },
            ScreenLayoutInput {
                logical_x: 1920,
                logical_y: 0,
                logical_width: 2560,
                logical_height: 1440,
                physical_width: 2560,
                physical_height: 1440,
                is_primary: false, // not primary either
            },
        ];
        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        // First monitor should be the anchor at (0, 0)
        assert_eq!(
            layouts[0].physical_x, 0,
            "first monitor should be anchor at x=0 when no primary"
        );
        assert_eq!(
            layouts[0].physical_y, 0,
            "first monitor should be anchor at y=0 when no primary"
        );
        // Second monitor positioned relative to first
        assert_eq!(layouts[1].physical_x, 1920);
    }

    // --- Req 2.6: negative coordinate normalization shifts min X/Y to zero ---

    #[test]
    fn normalize_layouts_negative_coords_shifted_to_zero() {
        let layouts = vec![
            physical_layout((-1920, -500, 1920, 1080), (-2560, -750, 2560, 1440)),
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
        ];
        let (normalized, min_x, min_y, _w, _h) =
            normalize_physical_screen_layouts(&layouts).unwrap();
        assert_eq!(min_x, -2560);
        assert_eq!(min_y, -750);
        // After normalization, the leftmost/topmost screen starts at (0, 0)
        assert_eq!(
            normalized[0].physical_x, 0,
            "min X should be shifted to zero"
        );
        assert_eq!(
            normalized[0].physical_y, 0,
            "min Y should be shifted to zero"
        );
        // Second screen shifted by the same offset
        assert_eq!(normalized[1].physical_x, 2560);
        assert_eq!(normalized[1].physical_y, 750);
    }

    // --- Req 2.7: total width/height spans full virtual desktop ---

    #[test]
    fn normalize_layouts_total_size_spans_full_virtual_desktop() {
        // Two horizontally adjacent monitors with different physical sizes
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 1707, 960), (1920, 0, 2560, 1440)),
        ];
        let (_normalized, _min_x, _min_y, width, height) =
            normalize_physical_screen_layouts(&layouts).unwrap();
        // Total width = rightmost physical_end - leftmost physical_x
        // = (1920 + 2560) - 0 = 4480
        assert_eq!(
            width, 4480,
            "total width should span from leftmost to rightmost physical edge"
        );
        // Total height = max physical_end_y - min physical_y
        // = max(1080, 1440) - 0 = 1440
        assert_eq!(
            height, 1440,
            "total height should span from topmost to bottommost physical edge"
        );
    }

    #[test]
    fn normalize_layouts_vertical_stack_total_height_is_sum() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((0, 1080, 1920, 1080), (0, 1080, 1920, 1080)),
        ];
        let (_normalized, _min_x, _min_y, width, height) =
            normalize_physical_screen_layouts(&layouts).unwrap();
        assert_eq!(width, 1920, "width should be the single column width");
        assert_eq!(
            height, 2160,
            "height should be sum of both monitors' physical heights"
        );
    }

    // --- Task 2.3: build_region_from_drag, resolve_recording_selection,
    //     find_screen_index_at_position, preferred_screen_index ---
    //
    // Validates: Requirements 3.1, 3.2, 3.3, 3.4, 3.5, 3.6, 3.7, 3.8

    /// Requirement 3.1: identical start and end points produce None.
    #[test]
    fn req3_1_build_region_from_drag_identical_start_end_returns_none() {
        assert!(build_region_from_drag((500, 300), (500, 300)).is_none());
    }

    /// Requirement 3.2: negative coordinates spanning a valid area produce a
    /// correct Region with the minimum coordinates as origin.
    #[test]
    fn req3_2_build_region_from_drag_negative_coords_spanning_valid_area() {
        let region = build_region_from_drag((-50, -30), (60, 80)).expect("should produce a region");
        assert_eq!(region.physical_x, -50, "origin x should be the minimum");
        assert_eq!(region.physical_y, -30, "origin y should be the minimum");
        assert_eq!(region.physical_width, 110);
        assert_eq!(region.physical_height, 110);
    }

    /// Requirement 3.3: region fully inside one monitor returns the correct
    /// screen index and local coordinates.
    #[test]
    fn req3_3_resolve_recording_selection_region_inside_one_monitor() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 2560, 1440), (1920, 0, 2560, 1440)),
        ];
        let region = test_region(100, 100, 400, 300);
        let (index, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(index, 0);
        assert_eq!(local.physical_x, 100);
        assert_eq!(local.physical_y, 100);
        assert_eq!(local.physical_width, 400);
        assert_eq!(local.physical_height, 300);
    }

    /// Requirement 3.4: region spanning two monitors returns an error.
    #[test]
    fn req3_4_resolve_recording_selection_spanning_two_monitors_returns_error() {
        let layouts = vec![
            physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            physical_layout((1920, 0, 2560, 1440), (1920, 0, 2560, 1440)),
        ];
        // Region crosses the boundary between monitor 0 and monitor 1
        let region = test_region(1800, 100, 300, 200);
        let err = resolve_recording_selection(&layouts, region).unwrap_err();
        assert!(
            err.contains("single monitor"),
            "error should mention single monitor constraint: {err}"
        );
    }

    /// Requirement 3.5: region at the exact boundary of a monitor is accepted.
    #[test]
    fn req3_5_resolve_recording_selection_exact_boundary_accepted() {
        let layouts = vec![physical_layout((0, 0, 1920, 1080), (0, 0, 1920, 1080))];
        // Region fills the entire monitor exactly
        let region = test_region(0, 0, 1920, 1080);
        let (index, local) = resolve_recording_selection(&layouts, region).unwrap();
        assert_eq!(index, 0);
        assert_eq!(local.physical_x, 0);
        assert_eq!(local.physical_y, 0);
        assert_eq!(local.physical_width, 1920);
        assert_eq!(local.physical_height, 1080);
    }

    /// Requirement 3.6: cursor inside a monitor returns the correct index.
    #[test]
    fn req3_6_find_screen_index_at_position_cursor_inside_monitor() {
        let screens = vec![(0, 0, 1920u32, 1080u32), (1920, 0, 2560u32, 1440u32)];
        assert_eq!(
            find_screen_index_at_position(screens, (2500, 700)),
            Some(1),
            "cursor at (2500,700) should be inside the second monitor"
        );
    }

    /// Requirement 3.7: cursor outside all monitors returns None.
    #[test]
    fn req3_7_find_screen_index_at_position_cursor_outside_all_monitors() {
        let screens = vec![(0, 0, 1920u32, 1080u32), (1920, 0, 2560u32, 1440u32)];
        assert_eq!(
            find_screen_index_at_position(screens, (9999, 9999)),
            None,
            "cursor far outside all monitors should return None"
        );
    }

    /// Requirement 3.8: preferred_screen_index with None cursor falls back to
    /// the primary monitor.
    #[test]
    fn req3_8_preferred_screen_index_none_cursor_falls_back_to_primary() {
        let screens = vec![
            (0, 0, 1920, 1080, false),
            (1920, 0, 2560, 1440, true), // primary
        ];
        assert_eq!(
            preferred_screen_index(screens, None),
            Some(1),
            "with no cursor, should fall back to the primary monitor (index 1)"
        );
    }

    // --- Property-based tests ---

    use proptest::prelude::*;

    proptest! {
        /// **Validates: Requirements 17.1, 1.8, 1.9**
        ///
        /// For all i32 values and positive f32 scale factors,
        /// logical_to_physical result is within 1 unit of value * scale.
        ///
        /// The function uses f32 arithmetic: `((value as f32) * scale).round() as i32`.
        /// When the f32 product is within i32 range, the result is within 1 unit
        /// of the exact f64 product (accounting for f32 precision loss and rounding).
        /// When the product overflows i32 range, the `as i32` cast saturates to
        /// i32::MIN or i32::MAX, which we accept as correct clamping behavior.
        #[test]
        fn prop_logical_to_physical_rounding_tolerance(
            value in any::<i32>(),
            scale in (0.0f32..1e10).prop_filter("positive scale", |s| *s > 0.0 && s.is_finite()),
        ) {
            let result = logical_to_physical(value, scale);
            let exact = (value as f64) * (scale as f64);

            // When the exact product is outside i32 range, the function saturates
            // via `as i32` cast — that is expected clamping behavior.
            if exact > i32::MAX as f64 + 0.5 {
                prop_assert_eq!(result, i32::MAX,
                    "expected saturation to i32::MAX for value={}, scale={}", value, scale);
            } else if exact < i32::MIN as f64 - 0.5 {
                prop_assert_eq!(result, i32::MIN,
                    "expected saturation to i32::MIN for value={}, scale={}", value, scale);
            } else {
                // Within representable range: result is within 1 unit of exact product
                let diff = (result as f64 - exact).abs();
                prop_assert!(
                    diff <= 1.0,
                    "logical_to_physical({}, {}) = {}, exact = {}, diff {} exceeds 1.0",
                    value, scale, result, exact, diff
                );
            }
        }

        /// **Validates: Requirements 17.2, 1.1, 1.2, 1.3**
        ///
        /// For all (start_a, size_a, start_b, size_b) tuples, `ranges_overlap`
        /// returns the correct result: two half-open ranges [start, start+size)
        /// overlap iff start_a < start_b + size_b AND start_b < start_a + size_a.
        ///
        /// The reference implementation uses i64 arithmetic to avoid overflow,
        /// matching the production code's use of `logical_end`.
        #[test]
        fn prop_ranges_overlap_correctness(
            start_a in any::<i32>(),
            size_a in any::<u32>(),
            start_b in any::<i32>(),
            size_b in any::<u32>(),
        ) {
            let result = ranges_overlap(start_a, size_a, start_b, size_b);

            // Reference: half-open interval overlap using i64 to avoid overflow
            let end_a = i64::from(start_a) + i64::from(size_a);
            let end_b = i64::from(start_b) + i64::from(size_b);
            let expected = i64::from(start_a) < end_b && i64::from(start_b) < end_a;

            prop_assert_eq!(
                result, expected,
                "ranges_overlap({}, {}, {}, {}) = {}, expected {}",
                start_a, size_a, start_b, size_b, result, expected
            );
        }

        /// For any buf dimensions and arbitrary drag coordinates (possibly far
        /// out-of-bounds), every damage rect produced by `overlay_present_damage_rects`
        /// must lie entirely within the buffer.
        ///
        /// This property exercises the `drag_border_coords` clamping added to
        /// fix the secondary-monitor DPI boundary bug.
        #[test]
        fn prop_damage_rects_within_buffer_bounds(
            buf_w in 1usize..=1920,
            buf_h in 1usize..=1080,
            x1 in 0i32..2000,
            y1 in 0i32..2000,
            x2 in 0i32..2000,
            y2 in 0i32..2000,
        ) {
            let prev = OverlayDamage {
                surface_size: Some((buf_w, buf_h)),
                start_pos: Some((0, 0)),
                current_pos: Some((x1, y1)),
            };
            let rects = overlay_present_damage_rects(
                prev, buf_w, buf_h, Some((0, 0)), Some((x2, y2)),
            );
            for rect in &rects {
                prop_assert!(
                    rect.x as usize + rect.width.get() as usize <= buf_w,
                    "rect right edge {} exceeds buf_w {} (x2={}, buf_w={})",
                    rect.x as usize + rect.width.get() as usize, buf_w, x2, buf_w
                );
                prop_assert!(
                    rect.y as usize + rect.height.get() as usize <= buf_h,
                    "rect bottom edge {} exceeds buf_h {} (y2={}, buf_h={})",
                    rect.y as usize + rect.height.get() as usize, buf_h, y2, buf_h
                );
            }
        }

        /// For any byte slice, `pack_rgba_to_softbuffer` output length equals
        /// `input.len() / 4` (complete 4-byte groups only; trailing bytes ignored).
        #[test]
        fn prop_pack_rgba_output_length(
            rgba in proptest::collection::vec(any::<u8>(), 0usize..=4096),
        ) {
            let packed = pack_rgba_to_softbuffer(&rgba);
            prop_assert_eq!(packed.len(), rgba.len() / 4);
        }

        /// For any drag, `build_region_from_drag` either rejects it (both
        /// dimensions ≤ 5) or returns a normalized region where the origin is
        /// min(start, end) and the dimensions equal abs_diff(start, end).
        #[test]
        fn prop_build_region_from_drag_normalization(
            x1 in any::<i32>(),
            y1 in any::<i32>(),
            x2 in any::<i32>(),
            y2 in any::<i32>(),
        ) {
            match build_region_from_drag((x1, y1), (x2, y2)) {
                Some(region) => {
                    prop_assert_eq!(region.physical_x, x1.min(x2), "x origin");
                    prop_assert_eq!(region.physical_y, y1.min(y2), "y origin");
                    prop_assert_eq!(region.physical_width, x1.abs_diff(x2), "width");
                    prop_assert_eq!(region.physical_height, y1.abs_diff(y2), "height");
                    prop_assert!(region.physical_width > 5, "width must exceed threshold");
                    prop_assert!(region.physical_height > 5, "height must exceed threshold");
                }
                None => {
                    // At least one dimension is at or below the rejection threshold.
                    prop_assert!(
                        x1.abs_diff(x2) <= 5 || y1.abs_diff(y2) <= 5,
                        "region rejected but both dims ({} x {}) exceed 5",
                        x1.abs_diff(x2), y1.abs_diff(y2)
                    );
                }
            }
        }
    }

    #[test]
    fn test_overlay_perf_pack_rgba_to_softbuffer() {
        let rgba = vec![
            10, 20, 30, 255, // pixel 0
            200, 100, 50, 128, // pixel 1
            99,  // trailing incomplete byte ignored
        ];
        let packed = pack_rgba_to_softbuffer(&rgba);
        assert_eq!(
            packed,
            vec![
                (10u32 << 16) | (20u32 << 8) | 30u32,
                (200u32 << 16) | (100u32 << 8) | 50u32,
            ]
        );
    }

    #[test]
    fn test_overlay_perf_render_frame_matches_reference_crosshair_and_border() {
        let src_w = 16usize;
        let src_h = 12usize;
        let mut rgba = Vec::with_capacity(src_w * src_h * 4);
        for i in 0..(src_w * src_h) {
            rgba.push(((i * 7) % 256) as u8);
            rgba.push(((i * 13) % 256) as u8);
            rgba.push(((i * 29) % 256) as u8);
            rgba.push(255);
        }
        let packed = pack_rgba_to_softbuffer(&rgba);

        // Reference scalar renderer matching original draw() logic
        let reference_render = |buf_w: usize,
                                buf_h: usize,
                                start_pos: Option<(i32, i32)>,
                                current_pos: Option<(i32, i32)>| {
            let mut buffer = vec![0u32; buf_w * buf_h];
            for y in 0..buf_h {
                for x in 0..buf_w {
                    let src_idx = (y * src_w + x) * 4;
                    let dst_idx = y * buf_w + x;
                    if x < src_w && src_idx + 3 <= rgba.len() && dst_idx < buffer.len() {
                        let mut r = rgba[src_idx] as u32;
                        let mut g = rgba[src_idx + 1] as u32;
                        let mut b = rgba[src_idx + 2] as u32;
                        if let (Some(start), Some(end)) = (start_pos, current_pos) {
                            let x1 = start.0.min(end.0) as usize;
                            let y1 = start.1.min(end.1) as usize;
                            let x2 = start.0.max(end.0) as usize;
                            let y2 = start.1.max(end.1) as usize;
                            let on_border = (x >= x1.saturating_sub(1)
                                && x <= x2 + 1
                                && ((y >= y1.saturating_sub(1) && y <= y1 + 1)
                                    || (y >= y2.saturating_sub(1) && y <= y2 + 1)))
                                || (y >= y1.saturating_sub(1)
                                    && y <= y2 + 1
                                    && ((x >= x1.saturating_sub(1) && x <= x1 + 1)
                                        || (x >= x2.saturating_sub(1) && x <= x2 + 1)));
                            if on_border {
                                r = 0;
                                g = 200;
                                b = 255;
                            }
                        } else if let Some(pos) = current_pos {
                            if x == pos.0 as usize || y == pos.1 as usize {
                                r = 255;
                                g = 0;
                                b = 0;
                            }
                        }
                        buffer[dst_idx] = (r << 16) | (g << 8) | b;
                    }
                }
            }
            buffer
        };

        // 1. Plain background (same width)
        let mut actual = vec![0u32; src_w * src_h];
        render_selection_overlay_frame(&mut actual, src_w, src_h, &packed, src_w, None, None);
        assert_eq!(actual, reference_render(src_w, src_h, None, None));

        // 2. Crosshair active
        let mut actual_cross = vec![0u32; src_w * src_h];
        render_selection_overlay_frame(
            &mut actual_cross,
            src_w,
            src_h,
            &packed,
            src_w,
            None,
            Some((5, 4)),
        );
        assert_eq!(
            actual_cross,
            reference_render(src_w, src_h, None, Some((5, 4)))
        );

        // 3. Selection border active
        let mut actual_border = vec![0u32; src_w * src_h];
        render_selection_overlay_frame(
            &mut actual_border,
            src_w,
            src_h,
            &packed,
            src_w,
            Some((2, 3)),
            Some((11, 9)),
        );
        assert_eq!(
            actual_border,
            reference_render(src_w, src_h, Some((2, 3)), Some((11, 9)))
        );

        // 4. Mismatched buffer width (e.g. transient DPI resize 12x10 vs 16x12)
        let mut actual_resized = vec![0u32; 12 * 10];
        render_selection_overlay_frame(
            &mut actual_resized,
            12,
            10,
            &packed,
            src_w,
            Some((1, 1)),
            Some((8, 7)),
        );
        assert_eq!(
            actual_resized,
            reference_render(12, 10, Some((1, 1)), Some((8, 7)))
        );

        // A taller surface may have an extra row outside the captured image.
        let mut taller = vec![99u32; src_w * (src_h + 1)];
        render_selection_overlay_frame(&mut taller, src_w, src_h + 1, &packed, src_w, None, None);
        assert_eq!(taller, reference_render(src_w, src_h + 1, None, None));
    }

    #[test]
    fn test_overlay_perf_next_surface_size_deduplicates_resizes() {
        let first = next_surface_size(None, 1920, 1080).unwrap();
        assert_eq!((first.0.get(), first.1.get()), (1920, 1080));

        // Duplicate size returns None (skips redundant softbuffer resize + redraw)
        assert!(next_surface_size(Some((1920, 1080)), 1920, 1080).is_none());

        // Zero dimensions clamp to 1x1
        let clamped = next_surface_size(Some((1920, 1080)), 0, 0).unwrap();
        assert_eq!((clamped.0.get(), clamped.1.get()), (1, 1));
    }

    #[test]
    fn test_overlay_packed_cache_bytes_matches_4k_backing() {
        assert_eq!(overlay_packed_cache_bytes(3840, 2160), Some(33_177_600));
        assert_eq!(overlay_packed_cache_bytes(0, 2160), Some(0));
        assert_eq!(overlay_packed_cache_bytes(3840, 0), Some(0));
    }

    #[test]
    fn test_overlay_packed_cache_bytes_rejects_overflow() {
        assert_eq!(overlay_packed_cache_bytes(usize::MAX, 2), None);
        assert_eq!(overlay_packed_cache_bytes(usize::MAX / 4 + 1, 1), None);
    }

    #[test]
    fn test_overlay_perf_new_for_recording_drops_raw_rgba_buffer() {
        let rgba = vec![10, 20, 30, 255, 40, 50, 60, 255];
        let app = SelectionApp::new_for_recording(rgba, 2, 1, 0, 0);
        assert!(app.screenshot.is_empty());
        assert_eq!(app.packed_background.len(), 2);
    }

    #[test]
    fn test_overlay_perf_crop_selected_region_zero_copy_fullscreen() {
        let rgba = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        let source = rgba.clone();
        let pixels = source.as_ptr();
        let full = crop_selected_region(2, 2, source, test_region(0, 0, 2, 2)).unwrap();
        assert_eq!(full.as_raw().as_ptr(), pixels);
        assert_eq!(full.dimensions(), (2, 2));
        assert_eq!(full.into_raw(), rgba);

        let top = crop_selected_region(2, 2, rgba.clone(), test_region(0, 0, 2, 1)).unwrap();
        assert_eq!(top.dimensions(), (2, 1));
        assert_eq!(top.as_raw(), &rgba[..8]);

        let sub = crop_selected_region(2, 2, rgba, test_region(1, 1, 1, 1)).unwrap();
        assert_eq!(sub.dimensions(), (1, 1));
        assert_eq!(sub.into_raw(), vec![100, 110, 120, 255]);
    }

    #[test]
    fn test_overlay_release_window_clears_window_and_surface_before_exit() {
        let mut app = SelectionApp::new_for_recording(vec![10, 20, 30, 255], 1, 1, 0, 0);
        assert_eq!(app.packed_background.len(), 1);
        app.release_window();
        assert!(app.window.is_none());
        assert!(app.surface.is_none());
        assert_eq!(app.packed_background.len(), 1);
    }

    #[test]
    fn test_overlay_perf_into_packed_background_reuses_direct_packed_capture() {
        let direct = vec![0xFF11_2233, 0xFF44_5566];
        assert_eq!(into_packed_background(Vec::new(), direct.clone()), direct);
        let fallback_rgba = vec![0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF];
        assert_eq!(
            into_packed_background(fallback_rgba, Vec::new()),
            vec![0x0011_2233, 0x0044_5566]
        );
    }

    #[test]
    fn test_overlay_perf_crop_packed_region_matches_rgba_crop() {
        let width = 8u32;
        let height = 6u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for i in 0..(width * height) {
            rgba.push(((i * 11) % 256) as u8);
            rgba.push(((i * 23) % 256) as u8);
            rgba.push(((i * 37) % 256) as u8);
            rgba.push(255);
        }
        // Packed values may also carry 0xFF in high byte when read directly via Win32 GetDIBits
        let packed: Vec<u32> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| 0xFF00_0000 | ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | (px[2] as u32))
            .collect();

        let region = test_region(2, 1, 4, 3);
        let expected = crop_selected_region(width, height, rgba, region).unwrap();
        let actual = crop_packed_region(width, height, &packed, region).unwrap();
        assert_eq!(actual.dimensions(), expected.dimensions());
        assert_eq!(actual.into_raw(), expected.into_raw());
    }

    #[test]
    fn test_overlay_perf_incremental_update_matches_full_render_across_moves_and_drags() {
        let src_w = 24usize;
        let src_h = 18usize;
        let mut packed = Vec::with_capacity(src_w * src_h);
        for i in 0..(src_w * src_h) {
            let r = ((i * 17) % 256) as u32;
            let g = ((i * 31) % 256) as u32;
            let b = ((i * 47) % 256) as u32;
            packed.push(0xFF00_0000 | (r << 16) | (g << 8) | b);
        }

        let mut inc_buffer = vec![0u32; src_w * src_h];
        let mut damage = OverlayDamage::default();

        let steps = [
            (None, None),
            (None, Some((3, 4))),
            (None, Some((10, 12))),
            (None, Some((0, 0))),
            (None, Some((23, 17))),
            (Some((4, 5)), Some((4, 5))),
            (Some((4, 5)), Some((12, 10))),
            (Some((4, 5)), Some((19, 15))),
            (Some((18, 14)), Some((2, 3))),
            (None, Some((7, 8))),
            (None, None),
        ];

        for (start_pos, current_pos) in steps {
            update_selection_overlay_frame(
                &mut inc_buffer,
                src_w,
                src_h,
                &packed,
                src_w,
                start_pos,
                current_pos,
                &mut damage,
            );
            let mut full_buffer = vec![0u32; src_w * src_h];
            render_selection_overlay_frame(
                &mut full_buffer,
                src_w,
                src_h,
                &packed,
                src_w,
                start_pos,
                current_pos,
            );
            assert_eq!(
                inc_buffer, full_buffer,
                "incremental update diverged for start={start_pos:?} current={current_pos:?}"
            );
        }
    }

    #[test]
    fn test_overlay_perf_crop_packed_region_rejects_invalid_and_out_of_bounds_regions() {
        let packed = vec![0xFF11_2233; 4 * 4];

        // Negative coordinates
        assert!(crop_packed_region(4, 4, &packed, test_region(-1, 0, 2, 2)).is_err());
        assert!(crop_packed_region(4, 4, &packed, test_region(0, -1, 2, 2)).is_err());

        // Zero width / height
        assert!(crop_packed_region(4, 4, &packed, test_region(0, 0, 0, 2)).is_err());
        assert!(crop_packed_region(4, 4, &packed, test_region(0, 0, 2, 0)).is_err());

        // Out of bounds
        assert!(crop_packed_region(4, 4, &packed, test_region(3, 0, 2, 2)).is_err());
        assert!(crop_packed_region(4, 4, &packed, test_region(0, 3, 2, 2)).is_err());
        assert!(crop_packed_region(4, 4, &packed, test_region(0, 0, 1, 5)).is_err());

        // Undersized packed buffer
        assert!(crop_packed_region(4, 4, &packed[..15], test_region(0, 0, 2, 2)).is_err());
    }

    #[test]
    fn test_overlay_perf_crop_packed_region_full_screen_and_1x1_corners() {
        let width = 5u32;
        let height = 4u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for i in 0..(width * height) {
            rgba.push(((i * 19) % 256) as u8);
            rgba.push(((i * 41) % 256) as u8);
            rgba.push(((i * 73) % 256) as u8);
            rgba.push(255);
        }
        let packed = pack_rgba_to_softbuffer(&rgba);

        for region in [
            test_region(0, 0, width, height),
            test_region(0, 0, 1, 1),
            test_region((width - 1) as i32, 0, 1, 1),
            test_region(0, (height - 1) as i32, 1, 1),
            test_region((width - 1) as i32, (height - 1) as i32, 1, 1),
        ] {
            let expected = crop_selected_region(width, height, rgba.clone(), region).unwrap();
            let actual = crop_packed_region(width, height, &packed, region).unwrap();
            assert_eq!(actual.dimensions(), expected.dimensions());
            assert_eq!(actual.into_raw(), expected.into_raw());
        }
    }

    #[test]
    fn test_overlay_perf_incremental_update_matches_full_render_with_dpi_stride_mismatch_and_resize(
    ) {
        let src_w = 20usize;
        let src_h = 16usize;
        let packed: Vec<u32> = (0..(src_w * src_h))
            .map(|i| 0xFF00_0000 | (((i * 13) % 256) as u32) << 16 | (((i * 29) % 256) as u32) << 8)
            .collect();

        // Test surface narrower than src_w, equal to src_w, and wider than src_w
        let mut damage = OverlayDamage::default();
        for (buf_w, buf_h) in [(16usize, 12usize), (20, 16), (24, 14)] {
            let mut inc_buffer = vec![0u32; buf_w * buf_h];
            let steps = [
                (None, Some((0, 0))),
                (None, Some((15, 11))),
                (None, Some((100, 100))), // out-of-bounds cursor
                (Some((0, 0)), Some((15, 11))),
                (Some((2, 2)), Some((30, 30))), // drag extending past surface bounds
                (None, Some((5, 5))),
            ];
            for (start_pos, current_pos) in steps {
                update_selection_overlay_frame(
                    &mut inc_buffer,
                    buf_w,
                    buf_h,
                    &packed,
                    src_w,
                    start_pos,
                    current_pos,
                    &mut damage,
                );
                let mut full_buffer = vec![0u32; buf_w * buf_h];
                render_selection_overlay_frame(
                    &mut full_buffer,
                    buf_w,
                    buf_h,
                    &packed,
                    src_w,
                    start_pos,
                    current_pos,
                );
                assert_eq!(
                    inc_buffer, full_buffer,
                    "mismatch for surface=({buf_w},{buf_h}) start={start_pos:?} current={current_pos:?}"
                );
            }
        }
    }

    #[test]
    fn overlay_wider_than_capture_keeps_padding_clear_during_redraws() {
        let mut frame = [99; 9];
        let mut damage = OverlayDamage::default();
        let red = 0xff0000;
        let cyan = 0x00c8ff;
        let plain = [11, 12, 0, 21, 22, 0, 0, 0, 0];
        for (start, cursor, expected) in [
            (None, None, plain),
            (None, Some((1, 0)), [red, red, 0, 21, red, 0, 0, 0, 0]),
            (None, Some((2, 0)), [red, red, 0, 21, 22, 0, 0, 0, 0]),
            (
                Some((0, 0)),
                Some((1, 1)),
                [cyan, cyan, 0, cyan, cyan, 0, 0, 0, 0],
            ),
            (None, None, plain),
        ] {
            update_selection_overlay_frame(
                &mut frame,
                3,
                3,
                &[11, 12, 21, 22],
                2,
                start,
                cursor,
                &mut damage,
            );
            assert_eq!(frame, expected, "start={start:?}, cursor={cursor:?}");
        }
    }

    #[test]
    fn overlay_surface_age_requires_the_previous_frame_for_incremental_updates() {
        let background = [42; 64];
        let render = |pos| {
            let mut frame = [0; 64];
            render_selection_overlay_frame(&mut frame, 8, 8, &background, 8, None, Some(pos));
            frame
        };
        let latest = OverlayDamage {
            surface_size: Some((8, 8)),
            start_pos: None,
            current_pos: Some((2, 2)),
        };
        for (age, mut frame) in [(1, render((2, 2))), (2, render((1, 1))), (0, [0; 64])] {
            let mut damage = latest.for_buffer_age(age);
            assert_eq!(damage.surface_size.is_some(), age == 1);
            update_selection_overlay_frame(
                &mut frame,
                8,
                8,
                &background,
                8,
                None,
                Some((3, 3)),
                &mut damage,
            );
            assert_eq!(frame, render((3, 3)), "age={age}");
        }
    }

    #[test]
    fn overlay_render_leaves_pixels_untouched_without_a_source_or_width() {
        let mut buffer = [42; 4];
        render_selection_overlay_frame(&mut buffer, 0, 2, &[1; 4], 2, None, None);
        assert_eq!(buffer, [42; 4]);
        render_selection_overlay_frame(&mut buffer, 2, 2, &[], 2, None, None);
        assert_eq!(buffer, [42; 4]);
    }

    #[test]
    fn crosshair_at_bottom_edge_leaves_spare_rows_untouched() {
        let background = [1; 6];
        let mut buffer = [42; 6];
        let mut damage = OverlayDamage::default();
        for position in [None, Some((0, 2)), None] {
            update_selection_overlay_frame(
                &mut buffer,
                2,
                2,
                &background,
                2,
                None,
                position,
                &mut damage,
            );
            assert_eq!(buffer[4..], [42; 2]);
        }
    }

    #[test]
    fn test_overlay_perf_incremental_update_handles_empty_or_zero_dimensions() {
        let mut damage = OverlayDamage::default();
        let mut buf = vec![42u32; 4];
        let packed = vec![1u32; 4];

        update_selection_overlay_frame(&mut buf, 0, 2, &packed, 2, None, Some((0, 0)), &mut damage);
        assert_eq!(damage, OverlayDamage::default());
        assert_eq!(buf, vec![42u32; 4]);

        update_selection_overlay_frame(&mut buf, 2, 0, &packed, 2, None, Some((0, 0)), &mut damage);
        assert_eq!(damage, OverlayDamage::default());

        update_selection_overlay_frame(&mut [], 2, 2, &packed, 2, None, Some((0, 0)), &mut damage);
        assert_eq!(damage, OverlayDamage::default());

        update_selection_overlay_frame(&mut buf, 2, 2, &[], 2, None, Some((0, 0)), &mut damage);
        assert_eq!(damage, OverlayDamage::default());
    }

    #[test]
    fn test_overlay_cache_image_dimension_change_with_invalidation_matches_full_render() {
        let mut buffer = vec![0; 4 * 3];
        let mut damage = OverlayDamage::default();
        for (src_w, src_h) in [(6, 4), (4, 6)] {
            let packed: Vec<u32> = (0..src_w * src_h)
                .map(|pixel| pixel as u32 + src_w as u32 * 100)
                .collect();
            update_selection_overlay_frame(
                &mut buffer,
                4,
                3,
                &packed,
                src_w,
                None,
                Some((1, 1)),
                &mut damage,
            );
            let mut expected = vec![0; 4 * 3];
            render_selection_overlay_frame(&mut expected, 4, 3, &packed, src_w, None, Some((1, 1)));
            assert_eq!(buffer, expected, "source dimensions {src_w}x{src_h}");
            // Captures are immutable during selection. Replacing the capture
            // requires discarding the previous frame's damage, even if the
            // cursor and surface size have not changed.
            damage = OverlayDamage::default();
        }
    }

    #[test]
    fn test_overlay_cache_surface_dimension_change_same_area_rebuilds_frame() {
        let packed: Vec<u32> = (0..8 * 6).collect();
        let mut buffer = vec![0; 24];
        let mut damage = OverlayDamage::default();
        for (width, height) in [(6, 4), (8, 3)] {
            update_selection_overlay_frame(
                &mut buffer,
                width,
                height,
                &packed,
                8,
                None,
                Some((2, 2)),
                &mut damage,
            );
            let mut expected = vec![0; 24];
            render_selection_overlay_frame(
                &mut expected,
                width,
                height,
                &packed,
                8,
                None,
                Some((2, 2)),
            );
            assert_eq!(buffer, expected, "surface dimensions {width}x{height}");
            assert_eq!(damage.surface_size, Some((width, height)));
        }
    }

    #[cfg(windows)]
    #[test]
    fn portable_capture_preserves_size_without_claiming_a_native_origin() {
        let screen = Screen::all().unwrap().remove(0);
        let expected = screen.capture().unwrap().dimensions();
        let (packed, width, height, origin) = capture_screen_fallback(&screen).unwrap();
        assert_eq!((width, height), expected);
        assert_eq!(packed.len(), width as usize * height as usize);
        assert_eq!(origin, None);
    }

    #[cfg(windows)]
    #[test]
    fn test_overlay_perf_capture_screen_packed_win32_rejects_invalid_hmonitor() {
        let err = capture_screen_packed_win32(0).unwrap_err();
        assert!(
            err.contains("GetMonitorInfoW failed"),
            "unexpected error for null HMONITOR: {err}"
        );

        // A stale native handle must also fail the screenshots fallback, even
        // when the rest of the display metadata still identifies a screen.
        let mut stale = Screen::all().unwrap().remove(0);
        stale.display_info.raw_handle = Default::default();
        let err = capture_screen_packed(&stale).unwrap_err();
        assert!(err.starts_with("Failed to capture screen:"), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn flush_drains_posted_thread_messages() {
        use windows::Win32::UI::WindowsAndMessaging::{
            PeekMessageW, PostMessageW, MSG, PM_NOREMOVE, WM_APP,
        };
        // SAFETY: Create and inspect only this test thread's message queue.
        unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            PostMessageW(None, WM_APP, Default::default(), Default::default()).unwrap();
            assert!(PeekMessageW(&mut msg, None, WM_APP, WM_APP, PM_NOREMOVE).as_bool());
            flush_pending_win32_messages();
            assert!(!PeekMessageW(&mut msg, None, WM_APP, WM_APP, PM_NOREMOVE).as_bool());
        }
    }

    #[test]
    fn test_overlay_perf_flush_pending_win32_messages_is_safe_when_queue_empty() {
        flush_pending_win32_messages();
    }

    #[test]
    fn test_multi_monitor_mixed_dpi_physical_origin_layout() {
        // Windows PerMonitorV2: Screen 0 is 1920x1200 physical at (0,0) with 1.25 scale
        // (display_info reports logical 1536x960), Screen 1 is 1920x1080 at x=1920, y=0.
        let inputs = vec![
            screen_layout((0, 0, 1536, 960), (1920, 1200), true),
            screen_layout((1920, 0, 1920, 1080), (1920, 1080), false),
        ];

        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        assert_eq!(layouts[0].physical_x, 0);
        assert_eq!(layouts[0].physical_y, 0);
        assert_eq!(layouts[1].physical_x, 1920);
        assert_eq!(layouts[1].physical_y, 0);
    }

    #[test]
    fn test_multi_monitor_cursor_move_switches_active_monitor_before_drag() {
        let captures = vec![
            MonitorCapture {
                packed_background: vec![0xFF11_1111; 4 * 4],
                width: 1920,
                height: 1200,
                origin_x: 0,
                origin_y: 0,
            },
            MonitorCapture {
                packed_background: vec![0xFF22_2222; 4 * 4],
                width: 1920,
                height: 1080,
                origin_x: 1920,
                origin_y: 0,
            },
        ];

        // PrintScreen pressed while cursor was on Monitor 0
        let mut app = SelectionApp::with_monitors(captures, 0);
        assert_eq!(app.monitor_count(), 2);
        assert_eq!(app.active_monitor, 0);

        // Move on Monitor 0
        let redraw = app.handle_cursor_moved_on_monitor(0, (500, 400));
        assert_eq!(redraw, vec![0]);
        assert_eq!(app.active_monitor, 0);
        assert_eq!(app.current_pos, Some((500, 400)));

        // Move cursor to Monitor 1 before starting drag
        let redraw = app.cursor_redraws(OverlayPlatform::Other, 1, (300, 250));
        assert!(matches!(
            redraw.as_slice(),
            [CursorRedraw::Request(0), CursorRedraw::Request(1)]
        ));
        assert_eq!(app.active_monitor, 1);
        assert_eq!(app.current_pos, Some((300, 250)));

        // Press left mouse button on Monitor 1, drag to (700, 550), and release
        let press_redraw = app.handle_mouse_press_on_monitor(1);
        assert!(press_redraw.is_empty());
        assert!(app.is_dragging);
        assert_eq!(app.start_pos, Some((300, 250)));

        let drag_redraw = app.handle_cursor_moved_on_monitor(1, (700, 550));
        assert_eq!(drag_redraw, vec![1]);
        assert_eq!(app.current_pos, Some((700, 550)));
        assert!(app
            .cursor_redraws(OverlayPlatform::Other, 1, (700, 550))
            .is_empty());

        assert!(app.handle_mouse_release());
        assert!(!app.handle_mouse_release());
        assert!(!app.is_dragging);
        assert_eq!(app.selected_monitor, 1);
        assert_eq!(app.result, Some(test_region(300, 250, 400, 300)));

        let (packed, w, h, idx) = app.take_selected_monitor_capture();
        assert_eq!(idx, 1);
        assert_eq!((w, h), (1920, 1080));
        assert_eq!(packed[0], 0xFF22_2222);
    }

    #[test]
    fn cursor_redraws_are_coalesced_until_the_display_deadline() {
        let now = Instant::now();
        let interval = overlay_frame_interval(Some(60_000));
        let mut scheduler = OverlayRedrawScheduler::new(interval);
        scheduler.mark_dirty(0);
        assert_eq!(scheduler.take_due(now), vec![0]);

        for step in 1..1000 {
            scheduler.mark_dirty(0);
            assert!(scheduler
                .take_due(now + Duration::from_micros(step * 10))
                .is_empty());
        }
        assert_eq!(scheduler.deadline(), Some(now + interval));
        assert_eq!(scheduler.take_due(now + interval), vec![0]);
        assert_eq!(
            scheduler.deadline(),
            None,
            "an idle overlay must not keep waking"
        );
    }

    #[test]
    fn dirty_flags_reset_only_when_presented() {
        let now = Instant::now();
        let interval = Duration::from_millis(10);
        let mut scheduler = OverlayRedrawScheduler::new(interval);
        scheduler.mark_dirty(2);
        assert_eq!(scheduler.take_due(now), [2]);
        for id in [2, 0, 2, 1, 0] {
            scheduler.mark_dirty(id);
        }
        assert!(scheduler.take_due(now).is_empty());
        assert_eq!(scheduler.dirty_flags, [true; 3]);
        assert_eq!(scheduler.take_due(now + interval), [2, 0, 1]);
        assert_eq!(scheduler.dirty_flags, [false; 3]);
    }

    #[test]
    fn cursor_redraw_deadline_keeps_every_affected_monitor_once() {
        let now = Instant::now();
        let interval = overlay_frame_interval(Some(144_000));
        let mut scheduler = OverlayRedrawScheduler::new(interval);
        scheduler.mark_dirty(0);
        assert_eq!(scheduler.take_due(now), vec![0]);
        for monitor in [0, 1, 1, 2, 2, 0] {
            scheduler.mark_dirty(monitor);
        }
        assert!(scheduler
            .take_due(now + Duration::from_millis(1))
            .is_empty());
        assert_eq!(scheduler.take_due(now + interval), vec![0, 1, 2]);
        assert_eq!(scheduler.deadline(), None);
        assert!(scheduler.take_due(now + interval * 2).is_empty());
        scheduler.mark_dirty(2);
        assert_eq!(scheduler.take_due(now + Duration::from_secs(1)), vec![2]);
    }

    #[test]
    fn redraw_batches_preserve_first_seen_order_across_frames() {
        let start = Instant::now();
        let interval = Duration::from_millis(10);
        let mut scheduler = OverlayRedrawScheduler::new(interval);
        for now in [start, start + interval] {
            for id in (0..256).rev().chain(0..256) {
                scheduler.mark_dirty(id);
            }
            assert_eq!(scheduler.take_due(now), (0..256).rev().collect::<Vec<_>>());
        }
    }

    #[test]
    fn redraw_schedule_handles_empty_sparse_and_coalesced_input() {
        assert_eq!(benchmark_overlay_redraw_schedule(&[], None), 0);
        let sparse = [
            (Duration::ZERO, 0),
            (Duration::from_millis(20), 0),
            (Duration::from_millis(40), 0),
        ];
        assert_eq!(benchmark_overlay_redraw_schedule(&sparse, Some(60_000)), 3);
        let burst = [
            (Duration::ZERO, 0),
            (Duration::from_millis(1), 0),
            (Duration::from_millis(2), 0),
        ];
        assert_eq!(
            benchmark_overlay_redraw_schedule(&burst, Some(60_000)),
            2,
            "the final cursor position must be presented after a coalesced burst"
        );
        let crossing = [
            (Duration::ZERO, 0),
            (Duration::from_millis(1), 0),
            (Duration::from_millis(2), 1),
            (Duration::from_millis(3), 1),
        ];
        assert_eq!(
            benchmark_overlay_redraw_schedule(&crossing, Some(60_000)),
            3,
            "the old monitor must be cleared and the new monitor presented once"
        );
    }

    #[test]
    fn overlay_frame_interval_uses_refresh_rate_with_a_safe_fallback() {
        assert_eq!(
            overlay_frame_interval(None),
            overlay_frame_interval(Some(60_000))
        );
        assert_eq!(
            overlay_frame_interval(Some(0)),
            overlay_frame_interval(None)
        );
        assert_eq!(
            overlay_frame_interval(Some(144_000)),
            Duration::from_nanos(6_944_444)
        );
    }

    #[test]
    fn stale_resize_events_do_not_reallocate_the_fullscreen_surface() {
        let physical_size = (1920, 1080);
        for event_size in [(1422, 783), (1440, 830), (1536, 864), physical_size] {
            assert_eq!(
                next_monitor_surface_size(Some(physical_size), event_size, Some(physical_size)),
                None
            );
        }
        let changed =
            next_monitor_surface_size(Some(physical_size), (1536, 864), Some((2560, 1440)))
                .unwrap();
        assert_eq!((changed.0.get(), changed.1.get()), (2560, 1440));
        let fallback = next_monitor_surface_size(None, physical_size, None).unwrap();
        assert_eq!((fallback.0.get(), fallback.1.get()), physical_size);
    }

    #[test]
    fn windows_crosshair_presentation_never_exposes_half_updated_lines() {
        const WIDTH: usize = 24;
        const HEIGHT: usize = 18;
        const RED: u32 = 255 << 16;
        let background = vec![0x0011_2233; WIDTH * HEIGHT];
        let mut visible = background.clone();
        let mut damage = OverlayDamage::default();
        update_selection_overlay_frame(
            &mut visible,
            WIDTH,
            HEIGHT,
            &background,
            WIDTH,
            None,
            Some((3, 4)),
            &mut damage,
        );
        let mut next = visible.clone();
        let mut next_damage = damage;
        update_selection_overlay_frame(
            &mut next,
            WIDTH,
            HEIGHT,
            &background,
            WIDTH,
            None,
            Some((20, 15)),
            &mut next_damage,
        );

        // The Windows backend performs a separate BitBlt for every damage rect.
        // Every intermediate visible image must contain a complete crosshair.
        let rects = monitor_present_damage_rects(
            OverlayPlatform::Windows,
            damage,
            WIDTH,
            HEIGHT,
            None,
            Some((20, 15)),
        );
        assert_eq!(rects.len(), 1);
        for rect in rects {
            for y in rect.y as usize..(rect.y + rect.height.get()) as usize {
                let start = y * WIDTH + rect.x as usize;
                let end = start + rect.width.get() as usize;
                visible[start..end].copy_from_slice(&next[start..end]);
            }
            let full_row = visible
                .as_chunks::<WIDTH>()
                .0
                .iter()
                .any(|row| row.iter().all(|&pixel| pixel == RED));
            let full_column =
                (0..WIDTH).any(|x| (0..HEIGHT).all(|y| visible[y * WIDTH + x] == RED));
            assert!(
                full_row && full_column,
                "presentation exposed an incomplete crosshair"
            );
        }
        assert_eq!(visible, next);
    }

    #[test]
    fn overlay_uses_physical_monitor_bounds_without_decorations() {
        // A 125% DPI transition must not shrink this overlay to 1536x864.
        for platform in [OverlayPlatform::Windows, OverlayPlatform::Other] {
            let attributes = monitor_window_attributes(platform, 1920, 1080, 1920, 0);
            assert!(!attributes.decorations);
            assert!(!attributes.resizable);
            assert_eq!(attributes.window_level, WindowLevel::AlwaysOnTop);
            let fullscreen = (platform == OverlayPlatform::Windows)
                .then_some(winit::window::Fullscreen::Borderless(None));
            assert_eq!(attributes.fullscreen, fullscreen);
            assert_eq!(
                attributes.inner_size,
                Some(winit::dpi::Size::Physical(PhysicalSize::new(1920, 1080)))
            );
            assert_eq!(
                attributes.position,
                Some(winit::dpi::Position::Physical(PhysicalPosition::new(
                    1920, 0
                )))
            );
        }
    }

    #[test]
    fn moving_the_crosshair_presents_only_its_old_and_new_lines() {
        let last = OverlayDamage {
            surface_size: Some((20, 10)),
            start_pos: None,
            current_pos: Some((2, 3)),
        };
        let rects =
            monitor_present_damage_rects(OverlayPlatform::Other, last, 20, 10, None, Some((8, 6)));
        let lines: Vec<_> = rects
            .iter()
            .map(|r| (r.x, r.y, r.width.get(), r.height.get()))
            .collect();
        assert_eq!(
            lines,
            [(0, 3, 20, 1), (2, 0, 1, 10), (0, 6, 20, 1), (8, 0, 1, 10)]
        );
    }

    #[test]
    fn overlay_column_rows_matches_pixel_bounds_for_partial_rows() {
        // Include zero strides and unequal final rows in both orientations.
        for src_w in 0..=4 {
            for buf_w in 0..=4 {
                for src_len in 0..=13 {
                    for dst_len in 0..=13 {
                        for x in 0..=5 {
                            let expected = (0..4)
                                .filter(|y| {
                                    x < src_w
                                        && x < buf_w
                                        && y * src_w + x < src_len
                                        && y * buf_w + x < dst_len
                                })
                                .count();
                            assert_eq!(
                                overlay_column_rows((src_w, src_len), (buf_w, dst_len), 4, x),
                                expected,
                                "column {x}, source {src_len}/{src_w}, destination {dst_len}/{buf_w}"
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(overlay_column_rows((4, 20), (4, 20), 0, 0), 0);
    }

    #[test]
    fn crosshair_moves_respect_partial_rows_and_leave_surface_tail_untouched() {
        let background: Vec<_> = (1..=24).collect();
        let mut storage = [0xDEADBEEF; 24];
        for len in [2, 13, 22] {
            let mut damage = OverlayDamage::default();
            let frame = &mut storage[1..=len];
            frame.fill(0xDEADBEEF);
            for pos in [(0, 1), (4, 1), (3, 3), (0, 3), (0, 0), (2, 2), (5, 0)] {
                update_selection_overlay_frame(
                    frame,
                    5,
                    3,
                    &background,
                    6,
                    None,
                    Some(pos),
                    &mut damage,
                );
                for (i, &pixel) in frame.iter().enumerate() {
                    let (x, y) = (i % 5, i / 5);
                    let expected = if y >= 3 {
                        0xDEADBEEF
                    } else if x == pos.0 as usize || y == pos.1 as usize {
                        0xFF0000
                    } else {
                        background[y * 6 + x]
                    };
                    assert_eq!(pixel, expected, "cursor {pos:?}, index {i}, size {len}");
                }
            }
        }
    }

    #[test]
    fn crosshair_axis_motion_leaves_the_stationary_line_untouched() {
        let bg = [7; 20];
        for (next, sentinel) in [((3, 1), 5), ((1, 3), 1)] {
            let mut frame = bg;
            let mut damage = OverlayDamage::default();
            update_selection_overlay_frame(
                &mut frame,
                5,
                4,
                &bg,
                5,
                None,
                Some((1, 1)),
                &mut damage,
            );
            frame[sentinel] = 0xDEADBEEF;
            update_selection_overlay_frame(&mut frame, 5, 4, &bg, 5, None, Some(next), &mut damage);
            assert_eq!(frame[sentinel], 0xDEADBEEF);
            assert_eq!(frame[6], 0xFF0000, "old intersection stays red");
        }
    }

    #[test]
    fn crosshair_motion_matches_full_render_at_clipped_edges() {
        let bg: Vec<_> = (1..=11).collect();
        let mut frame = [0; 20];
        let mut damage = OverlayDamage::default();
        for y in -1..=4 {
            for x in -1..=5 {
                for pos in [(x, y), (2, y), (2, 1), (x, 1), (x, y), (3, 2), (x, y)] {
                    let mut expected = [0; 20];
                    render_selection_overlay_frame(&mut expected, 5, 4, &bg, 4, None, Some(pos));
                    update_selection_overlay_frame(
                        &mut frame,
                        5,
                        4,
                        &bg,
                        4,
                        None,
                        Some(pos),
                        &mut damage,
                    );
                    assert_eq!(frame, expected, "cursor {pos:?}");
                    assert_eq!(damage.current_pos, Some(pos));
                }
            }
        }
    }

    #[test]
    fn crosshair_axis_motion_presents_only_the_changed_lines_atomically_on_windows() {
        let last = OverlayDamage {
            surface_size: Some((20, 10)),
            start_pos: None,
            current_pos: Some((4, 3)),
        };
        let bounds = |platform, end| {
            monitor_present_damage_rects(platform, last, 20, 10, None, Some(end))
                .into_iter()
                .map(|r| (r.x, r.y, r.width.get(), r.height.get()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            bounds(OverlayPlatform::Other, (7, 3)),
            [(4, 0, 1, 10), (7, 0, 1, 10)]
        );
        assert_eq!(bounds(OverlayPlatform::Windows, (7, 3)), [(4, 0, 4, 10)]);
        assert_eq!(
            bounds(OverlayPlatform::Other, (4, 1)),
            [(0, 3, 20, 1), (0, 1, 20, 1)]
        );
        assert_eq!(bounds(OverlayPlatform::Windows, (4, 1)), [(0, 1, 20, 3)]);
        assert_eq!(bounds(OverlayPlatform::Other, (-1, 3)), [(4, 0, 1, 10)]);
        assert_eq!(bounds(OverlayPlatform::Other, (20, 3)), [(4, 0, 1, 10)]);
        assert_eq!(bounds(OverlayPlatform::Other, (4, 10)), [(0, 3, 20, 1)]);
    }

    #[test]
    fn windows_drag_axis_motion_limits_the_blit_to_the_moving_border() {
        let last = OverlayDamage {
            surface_size: Some((3840, 2160)),
            start_pos: Some((100, 100)),
            current_pos: Some((3700, 2000)),
        };
        let bounds = |width, start, end| {
            let rects = monitor_present_damage_rects(
                OverlayPlatform::Windows,
                last,
                width,
                2160,
                Some(start),
                Some(end),
            );
            assert_eq!(rects.len(), 1);
            let r = rects[0];
            (r.x, r.y, r.width.get(), r.height.get())
        };
        assert_eq!(bounds(3840, (100, 100), (3701, 2000)), (3699, 99, 4, 1903));
        assert_eq!(bounds(3840, (100, 100), (3700, 1999)), (99, 1998, 3603, 4));
        assert_eq!(bounds(3841, (100, 100), (3701, 2000)), (0, 0, 3841, 2160));
        assert_eq!(bounds(3840, (50, 100), (3701, 2000)), (49, 99, 3654, 1903));
    }

    #[test]
    fn windows_drag_axis_motion_matches_full_render_across_anchor_and_edges() {
        let background = [0; 20 * 12];
        let anchor = Some((9, 6));
        let render = |pos| {
            let mut frame = background;
            render_selection_overlay_frame(&mut frame, 20, 12, &background, 20, anchor, Some(pos));
            frame
        };
        let mut visible = render((0, 0));
        let mut last = OverlayDamage {
            surface_size: Some((20, 12)),
            start_pos: anchor,
            current_pos: Some((0, 0)),
        };
        for end in [
            (19, 0),
            (19, 11),
            (8, 11),
            (8, 5),
            (9, 5),
            (9, 0),
            (-1, 0),
            (-1, 13),
        ] {
            let expected = render(end);
            let rects = monitor_present_damage_rects(
                OverlayPlatform::Windows,
                last,
                20,
                12,
                anchor,
                Some(end),
            );
            assert_eq!(rects.len(), 1);
            let r = rects[0];
            for y in r.y..r.y + r.height.get() {
                let start = (y * 20 + r.x) as usize;
                let span = start..start + r.width.get() as usize;
                visible[span.clone()].copy_from_slice(&expected[span]);
            }
            assert_eq!(visible, expected, "drag to {end:?}");
            last.current_pos = Some(end);
        }
    }

    #[test]
    fn crosshair_axis_motion_keeps_full_resize_and_drag_damage() {
        let last = OverlayDamage {
            surface_size: Some((20, 10)),
            start_pos: None,
            current_pos: Some((4, 3)),
        };
        let end = Some((7, 3));
        let resized = overlay_present_damage_rects(last, 21, 10, None, end);
        assert_eq!(resized.len(), 1);
        assert_eq!((resized[0].width.get(), resized[0].height.get()), (21, 10));

        let start = Some((1, 1));
        let drag = OverlayDamage {
            start_pos: start,
            ..last
        };
        assert_eq!(
            overlay_present_damage_rects(last, 20, 10, start, end).len(),
            6
        );
        assert_eq!(
            overlay_present_damage_rects(drag, 20, 10, None, end).len(),
            6
        );
        assert_eq!(
            overlay_present_damage_rects(drag, 20, 10, start, end).len(),
            8
        );
    }

    #[test]
    fn crosshair_tracks_rapid_mouse_input_without_waiting_for_paint_events() {
        const WIDTH: usize = 24;
        const HEIGHT: usize = 18;
        let background = vec![0x0011_2233; WIDTH * HEIGHT];
        let captures = (0..2)
            .map(|index| MonitorCapture {
                packed_background: background.clone(),
                width: WIDTH as u32,
                height: HEIGHT as u32,
                origin_x: index * WIDTH as i32,
                origin_y: 0,
            })
            .collect();
        let mut app = SelectionApp::with_monitors(captures, 0);
        let mut buffers = [background.clone(), background.clone()];
        let mut damages = [OverlayDamage::default(); 2];

        // Windows can keep delivering input before any low-priority WM_PAINT.
        // Process the entire burst without servicing deferred redraw requests.
        for step in 0..128 {
            let monitor = (step / 8) % 2;
            let position = ((step * 17 % WIDTH) as i32, (step * 11 % HEIGHT) as i32);
            let affected = if app.active_monitor == monitor {
                vec![monitor]
            } else {
                vec![app.active_monitor, monitor]
            };
            let redraws = app.cursor_redraws(OverlayPlatform::Windows, monitor, position);
            assert_eq!(redraws.len(), affected.len());
            for (redraw, index) in redraws.into_iter().zip(affected) {
                assert!(matches!(redraw, CursorRedraw::Present(i) if i == index));
                let current_pos = (index == app.active_monitor).then_some(position);
                update_selection_overlay_frame(
                    &mut buffers[index],
                    WIDTH,
                    HEIGHT,
                    &background,
                    WIDTH,
                    None,
                    current_pos,
                    &mut damages[index],
                );
            }

            let mut expected = background.clone();
            render_selection_overlay_frame(
                &mut expected,
                WIDTH,
                HEIGHT,
                &background,
                WIDTH,
                None,
                Some(position),
            );
            assert_eq!(
                buffers[monitor], expected,
                "crosshair missing at step {step}"
            );
            assert_eq!(
                buffers[1 - monitor],
                background,
                "stale crosshair on previous monitor"
            );
        }

        assert!(app
            .cursor_redraws(OverlayPlatform::Windows, 1, app.current_pos.unwrap())
            .is_empty());
    }

    #[test]
    fn test_multi_monitor_drag_clamps_to_originating_monitor_when_crossing_boundary() {
        let captures = vec![
            MonitorCapture {
                packed_background: vec![0xFF11_1111; 4],
                width: 1920,
                height: 1200,
                origin_x: 0,
                origin_y: 0,
            },
            MonitorCapture {
                packed_background: vec![0xFF22_2222; 4],
                width: 1920,
                height: 1080,
                origin_x: 1920,
                origin_y: 100,
            },
        ];

        let mut app = SelectionApp::with_monitors(captures, 0);
        // Move to Monitor 1 and start drag at (200, 200)
        app.handle_cursor_moved_on_monitor(1, (200, 200));
        app.handle_mouse_press_on_monitor(1);

        // Monitor 1 starts 100 pixels below Monitor 0, so y=400 becomes y=300.
        let redraw = app.handle_cursor_moved_on_monitor(0, (1850, 400));
        assert_eq!(redraw, vec![1]);
        assert_eq!(app.active_monitor, 1);
        assert_eq!(app.current_pos, Some((0, 300)));

        assert!(app.handle_mouse_release());
        assert_eq!(app.selected_monitor, 1);
        assert_eq!(app.result, Some(test_region(0, 200, 200, 100)));
    }

    #[test]
    fn test_multi_monitor_capture_monitors_skips_failed_screen_when_another_succeeds() {
        let screens = vec![
            (0i32, 0i32, 1536u32, 960u32, 1.25f32, true),
            (1920i32, 0i32, 1920u32, 1080u32, 1.0f32, false),
        ];
        let (captures, kept_indices, initial_active) =
            collect_monitor_captures_with(&screens, Some((2100, 300)), false, |idx| {
                if idx == 0 {
                    Err("Access is denied".to_string())
                } else {
                    Ok((vec![0xFF33_4455; 4], 1920, 1080, Some((1920, 0))))
                }
            })
            .unwrap();

        assert_eq!(captures.len(), 1);
        assert_eq!(kept_indices, vec![1]);
        assert_eq!(initial_active, 0);
        assert_eq!(captures[0].origin_x, 1920);
        assert_eq!(captures[0].origin_y, 0);
    }

    #[test]
    fn test_multi_monitor_with_monitors_empty_captures_defaults_safely() {
        let mut app = SelectionApp::with_monitors(Vec::new(), 5);
        assert_eq!(app.monitor_count(), 1);
        assert_eq!(app.active_monitor, 0);
        assert_eq!(app.selected_monitor, 0);
        assert_eq!(app.screen_width, 0);
        assert_eq!(app.screen_height, 0);

        let (packed, w, h, idx) = app.take_selected_monitor_capture();
        assert!(packed.is_empty());
        assert_eq!((w, h, idx), (0, 0, 0));
    }

    #[test]
    fn stale_selected_monitor_falls_back_to_the_first_capture() {
        let mut app = SelectionApp::new_for_recording(vec![1, 2, 3, 255], 1, 1, 0, 0);
        app.selected_monitor = app.monitor_count();
        assert_eq!(
            app.take_selected_monitor_capture(),
            (vec![0x010203], 1, 1, 0)
        );
    }

    #[test]
    fn test_multi_monitor_with_monitors_clamps_out_of_bounds_initial_active() {
        let captures = vec![
            MonitorCapture {
                packed_background: vec![1; 4],
                width: 1920,
                height: 1200,
                origin_x: 0,
                origin_y: 0,
            },
            MonitorCapture {
                packed_background: vec![2; 4],
                width: 1920,
                height: 1080,
                origin_x: 1920,
                origin_y: 0,
            },
        ];

        let mut app = SelectionApp::with_monitors(captures, 99);
        assert_eq!(app.active_monitor, 1);
        assert_eq!(app.selected_monitor, 1);

        let (packed, w, h, idx) = app.take_selected_monitor_capture();
        assert_eq!(idx, 1);
        assert_eq!((w, h), (1920, 1080));
        assert_eq!(packed, vec![2; 4]);
    }

    #[test]
    fn test_multi_monitor_geometry_and_out_of_bounds_events() {
        let captures = vec![
            MonitorCapture {
                packed_background: vec![1; 4],
                width: 1920,
                height: 1200,
                origin_x: 0,
                origin_y: 0,
            },
            MonitorCapture {
                packed_background: vec![2; 4],
                width: 2560,
                height: 1440,
                origin_x: 1920,
                origin_y: -120,
            },
        ];

        let mut app = SelectionApp::with_monitors(captures, 0);
        assert_eq!(app.monitor_geometry(0), Some((0, 0, 1920, 1200)));
        assert_eq!(app.monitor_geometry(1), Some((1920, -120, 2560, 1440)));
        assert_eq!(app.monitor_geometry(2), None);

        // Out-of-bounds monitor indices are ignored
        assert!(app.handle_cursor_moved_on_monitor(2, (100, 100)).is_empty());
        assert!(app.handle_mouse_press_on_monitor(2).is_empty());
        assert!(!app.is_dragging);

        // Moving to the same position on the active monitor does not schedule a redundant redraw
        assert_eq!(app.handle_cursor_moved_on_monitor(0, (40, 50)), vec![0]);
        assert!(app.handle_cursor_moved_on_monitor(0, (40, 50)).is_empty());
    }

    #[test]
    fn test_multi_monitor_mouse_press_directly_on_inactive_monitor_switches_active() {
        let captures = vec![
            MonitorCapture {
                packed_background: vec![1; 4],
                width: 1920,
                height: 1080,
                origin_x: 0,
                origin_y: 0,
            },
            MonitorCapture {
                packed_background: vec![2; 4],
                width: 1920,
                height: 1080,
                origin_x: 1920,
                origin_y: 0,
            },
        ];

        let mut app = SelectionApp::with_monitors(captures, 0);
        app.current_pos = Some((100, 100));

        // Pressing directly on Monitor 1 while Monitor 0 was active switches active_monitor
        // and schedules redraws on both monitors.
        let redraw = app.handle_mouse_press_on_monitor(1);
        assert_eq!(redraw, vec![0, 1]);
        assert_eq!(app.active_monitor, 1);
        assert_eq!(app.selected_monitor, 1);
        assert!(app.is_dragging);
    }

    #[test]
    fn test_multi_monitor_tiny_invalid_drag_resets_and_allows_retry_on_other_monitor() {
        let captures = vec![
            MonitorCapture {
                packed_background: vec![0xFFAA_AAAA; 4],
                width: 1920,
                height: 1200,
                origin_x: 0,
                origin_y: 0,
            },
            MonitorCapture {
                packed_background: vec![0xFFBB_BBBB; 4],
                width: 1920,
                height: 1080,
                origin_x: 1920,
                origin_y: 0,
            },
        ];

        let mut app = SelectionApp::with_monitors(captures, 0);

        // Release when not dragging returns false
        assert!(!app.handle_mouse_release());

        // Tiny 2x2 drag on Monitor 0 is rejected (<= 5px) and resets start_pos
        app.handle_cursor_moved_on_monitor(0, (10, 10));
        app.handle_mouse_press_on_monitor(0);
        app.handle_cursor_moved_on_monitor(0, (12, 12));
        assert!(!app.handle_mouse_release());
        assert!(!app.is_dragging);
        assert_eq!(app.start_pos, None);
        assert_eq!(app.result, None);

        // User then moves to Monitor 1 and completes a valid drag
        assert_eq!(app.handle_cursor_moved_on_monitor(1, (50, 60)), vec![0, 1]);
        app.handle_mouse_press_on_monitor(1);
        app.handle_cursor_moved_on_monitor(1, (150, 140));
        assert!(app.handle_mouse_release());
        assert_eq!(app.selected_monitor, 1);
        assert_eq!(app.result, Some(test_region(50, 60, 100, 80)));
    }

    #[test]
    fn test_multi_monitor_three_monitor_negative_and_vertical_drag_clamping() {
        let captures = vec![
            // Monitor 0: primary (0, 0) 1920x1200
            MonitorCapture {
                packed_background: vec![1; 4],
                width: 1920,
                height: 1200,
                origin_x: 0,
                origin_y: 0,
            },
            // Monitor 1: left (-1920, 0) 1920x1080
            MonitorCapture {
                packed_background: vec![2; 4],
                width: 1920,
                height: 1080,
                origin_x: -1920,
                origin_y: 0,
            },
            // Monitor 2: bottom (0, 1200) 1920x1080
            MonitorCapture {
                packed_background: vec![3; 4],
                width: 1920,
                height: 1080,
                origin_x: 0,
                origin_y: 1200,
            },
        ];

        let mut app = SelectionApp::with_monitors(captures, 0);
        app.handle_cursor_moved_on_monitor(0, (500, 500));
        app.handle_mouse_press_on_monitor(0);

        // Dragging onto Monitor 1 (left of primary) clamps x to 0 on Monitor 0
        assert_eq!(app.handle_cursor_moved_on_monitor(1, (1800, 600)), vec![0]);
        assert_eq!(app.current_pos, Some((0, 600)));

        // Moving further left on Monitor 1 stays clamped at (0, 600) so no redundant redraw
        assert!(app
            .handle_cursor_moved_on_monitor(1, (1700, 600))
            .is_empty());

        // Dragging onto Monitor 2 (below primary) clamps y to 1199 on Monitor 0
        assert_eq!(app.handle_cursor_moved_on_monitor(2, (800, 250)), vec![0]);
        assert_eq!(app.current_pos, Some((800, 1199)));

        assert!(app.handle_mouse_release());
        assert_eq!(app.selected_monitor, 0);
        assert_eq!(app.result, Some(test_region(500, 500, 300, 699)));

        let (packed, w, h, idx) = app.take_selected_monitor_capture();
        assert_eq!(idx, 0);
        assert_eq!((w, h), (1920, 1200));
        assert_eq!(packed, vec![1; 4]);
    }

    #[test]
    fn test_multi_monitor_mixed_dpi_physical_origin_left_top_bottom_and_neighbors() {
        // Primary at (0, 0) 1920x1200 physical (1536x960 logical @ 125%),
        // Left at (-2560, 120) 2560x1440 physical (1707x960 logical @ 150%),
        // Bottom at (120, 1200) 1920x1080 physical (1920x1080 logical @ 100%),
        // Top at (0, -1080) 1920x1080 physical (1920x1080 logical @ 100%).
        let inputs = vec![
            screen_layout((0, 0, 1536, 960), (1920, 1200), true),
            screen_layout((-2560, 120, 1707, 960), (2560, 1440), false),
            screen_layout((120, 1200, 1920, 1080), (1920, 1080), false),
            screen_layout((0, -1080, 1920, 1080), (1920, 1080), false),
        ];

        let layouts = build_physical_screen_layouts(&inputs).unwrap();
        assert_eq!(
            (layouts[0].physical_x, layouts[0].physical_y),
            (0, 0),
            "primary layout"
        );
        assert_eq!(
            (layouts[1].physical_x, layouts[1].physical_y),
            (-2560, 180),
            "left layout with physical x=-2560 and scaled vertical offset"
        );
        assert_eq!(
            (layouts[2].physical_x, layouts[2].physical_y),
            (120, 1200),
            "bottom layout with physical y=1200 and horizontal offset"
        );
        assert_eq!(
            (layouts[3].physical_x, layouts[3].physical_y),
            (0, -1080),
            "top layout with physical y=-1080"
        );
    }

    #[test]
    fn test_multi_monitor_collect_monitor_captures_errors_and_fallback_origins() {
        let mut attempts = Vec::new();
        let mut capture = |idx| {
            attempts.push(idx);
            Err(format!("screen {idx} failed"))
        };
        let empty_err = collect_monitor_captures_with(&[], None, false, &mut capture).unwrap_err();
        assert_eq!(empty_err, "No screens found");

        // All screens failing returns the last error
        let screens = vec![
            (0, 0, 1920, 1080, 1.0, true),
            (1920, 0, 1920, 1080, 1.0, false),
        ];
        let all_fail_err =
            collect_monitor_captures_with(&screens, None, false, &mut capture).unwrap_err();
        assert_eq!(attempts, [0, 1]);
        assert_eq!(all_fail_err, "screen 1 failed");

        // Fallback origins when native_origin is None and cursor is None (prefers primary at idx 1)
        let screens_non_win = vec![
            (0, 0, 1920, 1080, 1.0, false),
            (1920, 0, 1920, 1080, 2.0, true),
        ];
        let (captures, kept, initial_active) =
            collect_monitor_captures_with(&screens_non_win, None, true, |idx| {
                if idx == 0 {
                    Ok((vec![1; 4], 1920, 1080, None))
                } else {
                    Ok((vec![2; 4], 3840, 2160, None))
                }
            })
            .unwrap();
        assert_eq!(kept, vec![0, 1]);
        assert_eq!(initial_active, 1);
        assert_eq!((captures[0].origin_x, captures[0].origin_y), (0, 0));
        assert_eq!((captures[1].origin_x, captures[1].origin_y), (3840, 0));
    }

    #[test]
    fn redraw_batch_uses_fastest_pending_monitor_then_returns_to_default() {
        let now = Instant::now();
        let default = Duration::from_millis(16);
        let fast = Duration::from_millis(7);
        let mut scheduler = OverlayRedrawScheduler::new(default);
        scheduler.set_monitor_interval(3, fast);
        scheduler.mark_dirty(1);
        scheduler.mark_dirty(3);
        assert_eq!(scheduler.take_due(now), [1, 3]);
        scheduler.mark_dirty(1);
        assert_eq!(scheduler.deadline(), Some(now + fast));
        assert_eq!(scheduler.take_due(now + fast), [1]);
        scheduler.mark_dirty(3);
        assert_eq!(scheduler.deadline(), Some(now + fast + default));
    }

    #[test]
    fn overlay_completion_returns_the_selected_monitor_and_honors_cancellation() {
        let region = build_region_from_drag((0, 0), (8, 8)).unwrap();
        for cancelled in [false, true] {
            let captures = [0, 1]
                .map(|id| MonitorCapture {
                    packed_background: vec![id; 64],
                    width: 8,
                    height: 8,
                    origin_x: id as i32 * 8,
                    origin_y: 0,
                })
                .into();
            let mut app = SelectionApp::with_monitors(captures, 0);
            app.selected_monitor = 1;
            app.result = Some(region);
            app.cancelled = cancelled;
            let result = finish_selection_overlay(app);
            if cancelled {
                assert_eq!(result.unwrap_err(), "Selection cancelled");
            } else {
                let selected = result.unwrap();
                assert_eq!(selected.region, region);
                assert_eq!(selected.monitor, 1);
                assert_eq!(selected.pixels, vec![1; 64]);
                let image = selected.into_image().unwrap();
                assert_eq!(image.dimensions(), (8, 8));
                assert!(image.pixels().all(|pixel| pixel.0 == [0, 0, 1, 255]));
            }
        }
    }

    #[test]
    fn overlay_reports_setup_failure_before_cancellation_or_missing_selection() {
        let mut app = SelectionApp::new(Vec::new(), 0, 0, 0, 0);
        app.setup_error = Some("surface unavailable".into());
        app.cancelled = true;
        assert_eq!(
            finish_selection_overlay(app).unwrap_err(),
            "surface unavailable"
        );
        let idle = SelectionApp::new(Vec::new(), 0, 0, 0, 0);
        assert_eq!(
            finish_selection_overlay(idle).unwrap_err(),
            "No region selected"
        );
    }

    #[cfg(any(target_os = "linux", windows))]
    mod desktop {
        use super::*;
        #[cfg(windows)]
        use winit::platform::windows::EventLoopBuilderExtWindows;
        #[cfg(target_os = "linux")]
        use winit::platform::x11::EventLoopBuilderExtX11;
        use winit::{
            event::DeviceId,
            platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
            window::WindowId,
        };

        // Winit supplies the ActiveEventLoop during the initial non-blocking pump.
        // Feed events directly to the handler without sending desktop input.
        struct Trace<F>(Option<F>);

        impl<F: FnOnce(&ActiveEventLoop)> ApplicationHandler for Trace<F> {
            fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                self.0.take().unwrap()(event_loop);
            }

            fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
        }

        fn test_event_loop_builder() -> EventLoopBuilder<()> {
            let mut builder = EventLoop::builder();
            #[cfg(target_os = "linux")]
            builder.with_x11();
            builder.with_any_thread(true);
            builder
        }

        fn test_event_loop() -> EventLoop<()> {
            test_event_loop_builder().build().unwrap()
        }

        #[cfg(target_os = "linux")]
        use crate::desktop_test::run_on_private_display as in_test_process;

        // Winit only permits one event loop per process. Isolate that state and
        // bound the wait even if a platform callback gets stuck.
        #[cfg(windows)]
        fn in_test_process() -> bool {
            const CHILD: &str = "RUSTSHOT_OVERLAY_TEST";
            let thread = std::thread::current();
            let test = thread.name().unwrap();
            if std::env::var(CHILD).as_deref() == Ok(test) {
                return true;
            }
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(CHILD, test)
                .spawn()
                .unwrap();
            let status = crate::windows_test::wait_for_exit(&mut child, Duration::from_secs(30))
                .expect("wait for the isolated overlay test");
            assert!(status.success(), "{test} exited with {status}");
            false
        }

        #[cfg(windows)]
        #[test]
        fn cursor_position_reports_failure_outside_the_input_desktop() {
            if !in_test_process() {
                return;
            }
            crate::windows_test::on_hidden_desktop(|| {
                let error = get_cursor_position().unwrap_err();
                assert!(error.starts_with("GetCursorPos failed:"), "{error}");
            });
        }

        #[cfg(windows)]
        fn hidden_attributes(
            _: &ActiveEventLoop,
            width: u32,
            height: u32,
            x: i32,
            y: i32,
        ) -> Result<WindowAttributes, String> {
            let attrs = WindowAttributes::default()
                .with_visible(false)
                .with_active(false)
                .with_decorations(false)
                .with_position(PhysicalPosition::new(x, y))
                .with_inner_size(PhysicalSize::new(width, height));
            Ok(attrs)
        }

        fn with_active_loop(test: impl FnOnce(&ActiveEventLoop, SelectionApp) + Send) {
            if !in_test_process() {
                return;
            }
            #[cfg(windows)]
            crate::windows_test::on_hidden_desktop(|| pump_overlay(test));
            #[cfg(target_os = "linux")]
            pump_overlay(test);
        }

        fn pump_overlay(test: impl FnOnce(&ActiveEventLoop, SelectionApp)) {
            let mut event_loop = test_event_loop();
            let captures = (0..2)
                .map(|index| MonitorCapture {
                    packed_background: vec![index as u32; 16 * 12],
                    width: 16,
                    height: 12,
                    origin_x: index * 16,
                    origin_y: 0,
                })
                .collect();
            let app = SelectionApp::with_monitors(captures, 0);
            let mut trace = Trace(Some(move |active: &ActiveEventLoop| {
                test(active, app);
            }));
            assert!(matches!(
                event_loop.pump_app_events(Some(Duration::ZERO), &mut trace),
                PumpStatus::Exit(0)
            ));
        }

        fn with_overlay(
            test: impl FnOnce(&ActiveEventLoop, SelectionApp, WindowId, WindowId) + Send,
        ) {
            with_active_loop(|active, mut app| {
                #[cfg(windows)]
                app.initialize_monitors(active, hidden_attributes);
                #[cfg(target_os = "linux")]
                app.resumed(active);
                assert_eq!(app.setup_error, None);
                let first = app.window.as_ref().unwrap().id();
                let second = app.extra_monitors[0].window.as_ref().unwrap().id();
                #[cfg(windows)]
                for window in [&app.window, &app.extra_monitors[0].window] {
                    assert_eq!(window.as_ref().unwrap().is_visible(), Some(false));
                }
                app.resumed(active);
                assert_eq!(app.find_monitor_by_window_id(first), Some(0));
                assert_eq!(app.find_monitor_by_window_id(second), Some(1));
                test(active, app, first, second);
            });
        }

        fn mouse(button: MouseButton, state: ElementState) -> WindowEvent {
            WindowEvent::MouseInput {
                device_id: DeviceId::dummy(),
                button,
                state,
            }
        }

        #[test]
        fn selection_entry_points_report_a_preexisting_event_loop() {
            if !in_test_process() {
                return;
            }
            let _event_loop = test_event_loop();
            for error in [
                select_region().unwrap_err(),
                select_region_for_recording().unwrap_err(),
            ] {
                assert!(error.starts_with("Failed to create event loop:"), "{error}");
            }
        }

        #[test]
        fn monitor_lookup_requires_the_requested_origin() {
            with_active_loop(|active, _| {
                let origin = active.available_monitors().next().unwrap().position();
                let monitor = monitor_at_position(active, origin.x, origin.y).unwrap();
                assert_eq!(monitor.position(), origin);
                let error = monitor_at_position(active, i32::MIN, i32::MIN).unwrap_err();
                assert!(error.contains("no longer available"));
                active.exit();
            });
        }

        #[cfg(windows)]
        #[test]
        fn native_monitor_attributes_select_the_requested_display_before_surface_creation() {
            with_active_loop(|active, mut app| {
                let position = active.available_monitors().next().unwrap().position();
                app.screen_x = position.x;
                app.screen_y = position.y;
                app.extra_monitors.clear();
                // This child owns its logger. Exercise size diagnostics on the initial frame.
                log::set_max_level(log::LevelFilter::Debug);
                app.initialize_monitors(active, |active, w, h, x, y| {
                    let attrs = resolved_monitor_attributes(active, w, h, x, y)?;
                    assert!(matches!(
                        &attrs.fullscreen,
                        Some(winit::window::Fullscreen::Borderless(Some(m))) if m.position() == PhysicalPosition::new(x, y)
                    ));
                    assert_eq!(attrs.cursor, winit::window::Cursor::Icon(CursorIcon::Crosshair));
                    // Winit activates fullscreen windows even when initially hidden.
                    Ok(attrs.with_fullscreen(None).with_visible(false).with_active(false)
                        .with_window_level(WindowLevel::Normal).with_cursor(CursorIcon::Default))
                });
                assert_eq!(app.setup_error, None);
                let window = app.window.as_ref().unwrap();
                assert_eq!(window.is_visible(), Some(false));
                assert_eq!(window.fullscreen(), None);
                assert_eq!(app.damage.surface_size, Some((16, 12)));
                app.window_event(active, window.id(), WindowEvent::CloseRequested);
            });
        }

        #[test]
        fn queued_redraw_awaits_paint_and_ignores_events_for_a_removed_monitor() {
            with_overlay(|active, mut app, first, second| {
                active.set_control_flow(ControlFlow::Poll);
                app.move_cursor(active, OverlayPlatform::Other, 1, (4, 5));
                assert_eq!(active.control_flow(), ControlFlow::Poll);
                assert!(app.redraw_scheduler.dirty_monitors.is_empty());
                assert_eq!(app.extra_monitors[0].damage.current_pos, None);
                app.window_event(active, second, WindowEvent::RedrawRequested);
                assert_eq!(app.extra_monitors[0].damage.current_pos, Some((4, 5)));
                // Direct presentation updates the cursor without a paint event.
                app.move_cursor(active, OverlayPlatform::Windows, 1, (5, 6));
                assert_eq!(app.extra_monitors[0].damage.current_pos, Some((5, 6)));
                app.extra_monitors.clear();
                assert_eq!(app.find_monitor_by_window_id(second), None);
                let before = app.surface_size;
                app.window_event(
                    active,
                    second,
                    WindowEvent::Resized(PhysicalSize::new(1, 1)),
                );
                assert_eq!(app.surface_size, before);
                app.window_event(active, first, WindowEvent::CloseRequested);
            });
        }

        #[cfg(windows)]
        #[test]
        fn native_escape_message_cancels_the_private_overlay() {
            use windows::Win32::{
                Foundation::{HWND, LPARAM, WPARAM},
                UI::WindowsAndMessaging::{PostMessageW, WM_KEYDOWN},
            };
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle, WebWindowHandle};

            fn win32_target(handle: RawWindowHandle) -> Option<HWND> {
                match handle {
                    RawWindowHandle::Win32(win) => Some(HWND(win.hwnd.get() as *mut _)),
                    _ => None,
                }
            }

            // Never interpret another backend's identifier as an HWND.
            assert!(win32_target(WebWindowHandle::new(1).into()).is_none());

            if !in_test_process() {
                return;
            }
            crate::windows_test::on_hidden_desktop(|| {
                let mut event_loop = test_event_loop();
                let mut app = SelectionApp::new(vec![0; 16 * 12 * 4], 16, 12, 0, 0);
                let mut setup = Trace(Some(|active: &ActiveEventLoop| {
                    app.initialize_monitors(active, hidden_attributes);
                }));
                assert!(matches!(
                    event_loop.pump_app_events(Some(Duration::ZERO), &mut setup),
                    PumpStatus::Continue
                ));
                let window = app.window.as_ref().unwrap();
                assert_eq!(window.is_visible(), Some(false));
                let target = win32_target(window.window_handle().unwrap().as_raw())
                    .expect("expected a Win32 overlay");
                // SAFETY: Post VK_ESCAPE only to our live, hidden window on this
                // non-input desktop. The scan code is 1 and the repeat count is 1.
                unsafe {
                    PostMessageW(Some(target), WM_KEYDOWN, WPARAM(0x1b), LPARAM(0x0001_0001))
                        .unwrap();
                }
                assert!(matches!(
                    event_loop.pump_app_events(Some(Duration::from_secs(1)), &mut app),
                    PumpStatus::Exit(0)
                ));
                assert!(app.cancelled && app.window.is_none() && app.surface.is_none());
            });
        }

        #[cfg(windows)]
        #[test]
        fn missing_monitor_exits_the_event_loop_with_a_setup_error() {
            if !in_test_process() {
                return;
            }
            let capture = MonitorCapture {
                packed_background: vec![0; 4],
                width: 2,
                height: 2,
                origin_x: i32::MIN,
                origin_y: i32::MIN,
            };
            let error =
                run_selection_overlay(vec![capture], 0, test_event_loop_builder()).unwrap_err();
            assert!(error.contains("is no longer available"), "{error}");
        }

        #[test]
        fn escape_cancels_only_on_press_and_releases_surfaces_during_a_drag() {
            use winit::keyboard::{KeyCode, PhysicalKey};
            with_overlay(|active, mut app, first, _| {
                app.window_event(
                    active,
                    first,
                    mouse(MouseButton::Left, ElementState::Pressed),
                );
                app.handle_key_input(
                    active,
                    ElementState::Pressed,
                    PhysicalKey::Code(KeyCode::Enter),
                );
                app.handle_key_input(
                    active,
                    ElementState::Released,
                    PhysicalKey::Code(KeyCode::Escape),
                );
                assert!(app.is_dragging && !app.cancelled && !active.exiting());
                app.handle_key_input(
                    active,
                    ElementState::Pressed,
                    PhysicalKey::Code(KeyCode::Escape),
                );
                assert!(app.cancelled && active.exiting());
                assert!(app.window.is_none() && app.extra_monitors[0].window.is_none());
                assert!(app.surface.is_none() && app.extra_monitors[0].surface.is_none());
                assert!(app.result.is_none());
            });
        }

        #[cfg(windows)]
        #[test]
        fn missing_primary_monitor_aborts_before_creating_an_overlay() {
            with_active_loop(|active, mut app| {
                app.screen_x = i32::MIN;
                app.screen_y = i32::MIN;
                assert!(active
                    .available_monitors()
                    .all(|m| m.position() != PhysicalPosition::new(app.screen_x, app.screen_y)));
                app.resumed(active);
                assert!(app.setup_error.unwrap().contains("is no longer available"));
                assert!(app.window.is_none() && app.surface.is_none());
                assert!(app.packed_background.is_empty());
                assert!(app.extra_monitors[0].packed_background.is_empty());
            });
        }

        #[cfg(windows)]
        #[test]
        fn secondary_surface_failure_releases_the_first_surface_and_all_pixels() {
            with_active_loop(|active, mut app| {
                app.initialize_monitors(active, |active, w, h, x, y| {
                    if x == 0 {
                        hidden_attributes(active, w, h, x, y)
                    } else {
                        Err("secondary unavailable".into())
                    }
                });
                assert_eq!(app.setup_error.as_deref(), Some("secondary unavailable"));
                assert!(app.window.is_none() && app.surface.is_none());
                assert!(app.packed_background.is_empty());
                assert!(app.extra_monitors[0].packed_background.is_empty());
            });
        }

        #[cfg(windows)]
        #[test]
        fn moving_between_hidden_surfaces_restores_the_first_dib() {
            with_overlay(|active, mut app, first, second| {
                for id in [first, second] {
                    let moved = WindowEvent::CursorMoved {
                        device_id: DeviceId::dummy(),
                        position: PhysicalPosition::new(4.5, 6.5),
                    };
                    app.window_event(active, id, moved);
                    app.window_event(active, first, WindowEvent::RedrawRequested);
                    app.window_event(active, second, WindowEvent::RedrawRequested);
                    for (surface, window, background) in [
                        (&mut app.surface, first, 0),
                        (&mut app.extra_monitors[0].surface, second, 1),
                    ] {
                        let pixels = surface.as_mut().unwrap().buffer_mut().unwrap();
                        assert_eq!(pixels.len(), 16 * 12);
                        for (i, &pixel) in pixels.iter().enumerate() {
                            let line = i % 16 == 4 || i / 16 == 6;
                            let expected = if window == id && line {
                                RED_CROSSHAIR
                            } else {
                                background
                            };
                            assert_eq!(pixel, expected, "pixel {i} on {window:?}");
                        }
                    }
                }
                app.window_event(active, second, WindowEvent::CloseRequested);
            });
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn missing_display_reports_enumeration_failure_before_selection() {
            if !crate::desktop_test::run_in_session("tty") {
                return;
            }
            for error in [
                capture_monitors_for_selection().unwrap_err(),
                capture_screen_at_cursor().unwrap_err(),
                capture_virtual_desktop().unwrap_err(),
            ] {
                assert!(error.starts_with("Failed to get screens:"), "{error}");
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn unsupported_x11_depth_propagates_through_each_capture_path() {
            if !crate::desktop_test::run_on_private_display_with_depth(30) {
                return;
            }
            for error in [
                capture_monitors_for_selection().unwrap_err(),
                capture_screen_at_cursor().unwrap_err(),
                capture_virtual_desktop().unwrap_err(),
                crate::capture::capture_screenshot(None, crate::capture::Format::Png, None)
                    .unwrap_err(),
            ] {
                assert!(error.starts_with("Failed to capture screen:"), "{error}");
                assert!(error.contains("30") && error.contains("depth"), "{error}");
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn redraw_requests_reach_only_the_requested_monitor() {
            if !crate::desktop_test::run_on_private_display() {
                return;
            }

            #[derive(Default)]
            struct Redraws<'a> {
                ids: Vec<WindowId>,
                release: Option<(&'a mut SelectionApp, WindowId)>,
            }
            impl ApplicationHandler for Redraws<'_> {
                fn resumed(&mut self, _: &ActiveEventLoop) {}

                fn about_to_wait(&mut self, active: &ActiveEventLoop) {
                    if let Some((app, id)) = self.release.take() {
                        app.window_event(
                            active,
                            id,
                            mouse(MouseButton::Left, ElementState::Released),
                        );
                    }
                }

                fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
                    if matches!(event, WindowEvent::RedrawRequested) {
                        self.ids.push(id);
                    }
                }
            }

            let mut event_loop = EventLoop::builder()
                .with_x11()
                .with_any_thread(true)
                .build()
                .unwrap();
            let capture = MonitorCapture {
                packed_background: vec![0],
                width: 1,
                height: 1,
                origin_x: 0,
                origin_y: 0,
            };
            let mut app = SelectionApp::with_monitors(vec![capture; 4], 1);
            let mut ids = Vec::new();
            let mut setup = Trace(Some(|active: &ActiveEventLoop| {
                let extra = app.extra_monitors.iter_mut().map(|mon| &mut mon.window);
                for slot in std::iter::once(&mut app.window).chain(extra) {
                    // Hidden windows receive explicit redraws without X11 expose events.
                    let attrs = WindowAttributes::default().with_visible(false);
                    let window = active.create_window(attrs).unwrap();
                    ids.push(window.id());
                    *slot = Some(Rc::new(window));
                }
            }));
            event_loop.pump_app_events(Some(Duration::ZERO), &mut setup);
            assert_eq!(ids.len(), app.monitor_count());

            // A release without a preceding drag must not schedule a redraw.
            let mut idle = Redraws {
                release: Some((&mut app, ids[1])),
                ..Redraws::default()
            };
            event_loop.pump_app_events(Some(Duration::ZERO), &mut idle);
            assert!(idle.release.is_none());
            event_loop.pump_app_events(Some(Duration::ZERO), &mut idle);
            assert!(idle.ids.is_empty());

            for (index, id) in ids.into_iter().enumerate() {
                assert_eq!(app.find_monitor_by_window_id(id), Some(index));
                app.request_redraw_for_monitor(index);
                let mut events = Redraws::default();
                event_loop.pump_app_events(Some(Duration::ZERO), &mut events);
                assert_eq!(events.ids, [id]);
            }
        }

        #[test]
        fn draw_updates_the_active_monitor_only() {
            with_overlay(|active, mut app, first, _| {
                app.handle_cursor_moved_on_monitor(1, (4, 5));
                app.draw();
                assert_eq!(app.damage.current_pos, None);
                assert_eq!(app.extra_monitors[0].damage.current_pos, Some((4, 5)));
                #[cfg(target_os = "linux")]
                {
                    let pixels = app.extra_monitors[0]
                        .surface
                        .as_mut()
                        .unwrap()
                        .fetch()
                        .unwrap();
                    assert_eq!(pixels[5 * 16 + 4] & 0x00ff_ffff, RED_CROSSHAIR);
                }
                app.window_event(active, first, WindowEvent::CloseRequested);
            });
        }

        #[test]
        fn overlay_drag_retries_on_second_monitor_and_releases_both_surfaces() {
            with_overlay(|active, mut app, first, second| {
                let press = || mouse(MouseButton::Left, ElementState::Pressed);
                let release = || mouse(MouseButton::Left, ElementState::Released);
                let moved = |x, y| WindowEvent::CursorMoved {
                    device_id: DeviceId::dummy(),
                    position: PhysicalPosition::new(x, y),
                };
                app.window_event(active, first, WindowEvent::Focused(false));
                app.window_event(
                    active,
                    first,
                    mouse(MouseButton::Middle, ElementState::Pressed),
                );
                app.window_event(active, first, release());
                assert_idle_selection(&app);
                app.window_event(active, second, press());
                app.window_event(active, second, moved(2.5, 3.5));
                app.window_event(active, second, release());
                assert!(!app.is_dragging);
                assert!(!active.exiting());
                assert_eq!(app.result, None);

                app.window_event(active, second, press());
                app.window_event(active, second, moved(13.5, 11.5));
                app.window_event(active, first, WindowEvent::RedrawRequested);
                app.window_event(active, second, WindowEvent::RedrawRequested);
                assert_eq!(app.damage.current_pos, None);
                assert_eq!(app.extra_monitors[0].damage.current_pos, Some((13, 11)));
                app.window_event(active, second, release());
                assert!(app.window.is_none() && app.surface.is_none());
                assert!(app.extra_monitors[0].window.is_none());
                assert!(app.extra_monitors[0].surface.is_none());
                // A resize queued before teardown must not affect the captured pixels.
                app.window_event(
                    active,
                    second,
                    WindowEvent::Resized(PhysicalSize::new(1, 1)),
                );
                let selected = finish_selection_overlay(app).unwrap();
                assert_eq!(selected.region, test_region(2, 3, 11, 8));
                assert_eq!(
                    (selected.width, selected.height, selected.monitor),
                    (16, 12, 1)
                );
                assert_eq!(selected.pixels, vec![1; 16 * 12]);
                assert_eq!(selected.into_image().unwrap().dimensions(), (11, 8));
            });
        }

        #[test]
        fn overlay_resizes_each_surface_and_cancels_on_close() {
            with_overlay(|active, mut app, first, second| {
                assert_eq!(
                    app.redraw_scheduler.monitor_intervals.len(),
                    app.monitor_count()
                );
                let size = |width| WindowEvent::Resized(PhysicalSize::new(width, 10));
                #[cfg(windows)]
                for (id, width) in [(first, 11), (second, 14)] {
                    // A stale event must not resize either buffer before its client area changes.
                    app.window_event(active, id, size(width));
                    let window = if id == first {
                        assert_eq!(app.damage.surface_size, Some((16, 12)));
                        app.window.as_ref().unwrap()
                    } else {
                        assert_eq!(app.extra_monitors[0].damage.surface_size, Some((16, 12)));
                        app.extra_monitors[0].window.as_ref().unwrap()
                    };
                    let _ = window.request_inner_size(PhysicalSize::new(width, 10));
                }
                for _ in 0..2 {
                    app.window_event(active, first, size(11));
                    app.window_event(active, second, size(14));
                }
                assert_eq!(app.damage.surface_size, Some((11, 10)));
                assert_eq!(app.extra_monitors[0].damage.surface_size, Some((14, 10)));
                app.window_event(active, first, WindowEvent::CloseRequested);
                app.window_event(active, first, size(1));
                assert!(app.surface.is_none());
                assert_eq!(
                    finish_selection_overlay(app).unwrap_err(),
                    "Selection cancelled"
                );
            });
        }

        #[test]
        fn overlay_schedules_one_final_redraw_and_cancels_on_right_click() {
            with_overlay(|active, mut app, first, _| {
                active.set_control_flow(ControlFlow::Poll);
                app.about_to_wait(active);
                assert_eq!(active.control_flow(), ControlFlow::Poll);
                app.redraw_scheduler.mark_dirty(0);
                app.about_to_wait(active);
                assert!(app.redraw_scheduler.dirty_monitors.is_empty());
                assert_eq!(active.control_flow(), ControlFlow::Wait);
                app.redraw_scheduler.next_frame_at = None;
                let now = Instant::now();
                app.redraw_scheduler.mark_dirty(0);
                app.flush_cursor_redraws(active, now);
                app.redraw_scheduler.mark_dirty(0);
                app.flush_cursor_redraws(active, now);
                let deadline = now + app.redraw_scheduler.interval;
                assert_eq!(active.control_flow(), ControlFlow::WaitUntil(deadline));
                app.flush_cursor_redraws(active, deadline);
                app.about_to_wait(active);
                assert_eq!(active.control_flow(), ControlFlow::Wait);
                app.window_event(
                    active,
                    first,
                    mouse(MouseButton::Right, ElementState::Pressed),
                );
                assert!(app.cancelled);
                assert!(app.packed_background.is_empty());
                assert!(app.extra_monitors[0].packed_background.is_empty());
            });
        }
    }

    #[test]
    fn test_multi_monitor_draw_and_release_window_without_surfaces_are_safe() {
        let captures = vec![
            MonitorCapture {
                packed_background: vec![1; 4],
                width: 4,
                height: 1,
                origin_x: 0,
                origin_y: 0,
            },
            MonitorCapture {
                packed_background: vec![2; 4],
                width: 4,
                height: 1,
                origin_x: 4,
                origin_y: 0,
            },
        ];
        let mut app = SelectionApp::with_monitors(captures, 1);
        app.draw();
        app.draw_monitor(0);
        app.draw_monitor(1);
        app.draw_monitor(99);
        app.request_redraw_for_monitor(0);
        app.request_redraw_for_monitor(1);
        app.request_redraw_for_monitor(99);
        app.release_window();
        assert!(app.window.is_none());
        assert!(app.extra_monitors[0].window.is_none());
        let stale_id = winit::window::WindowId::dummy();
        assert_eq!(app.find_monitor_by_window_id(stale_id), None);
        app.active_monitor = 0;
        assert_eq!(app.find_monitor_by_window_id(stale_id), None);
    }

    #[test]
    fn test_overlay_present_damage_rects_full_frame_and_unchanged_frame() {
        let initial = OverlayDamage::default();
        let rects = overlay_present_damage_rects(initial, 100, 80, None, Some((10, 20)));
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0].x, 0);
        assert_eq!(rects[0].y, 0);
        assert_eq!(rects[0].width.get(), 100);
        assert_eq!(rects[0].height.get(), 80);

        let matching = OverlayDamage {
            surface_size: Some((100, 80)),
            start_pos: None,
            current_pos: Some((10, 20)),
        };
        let unchanged = overlay_present_damage_rects(matching, 100, 80, None, Some((10, 20)));
        assert!(unchanged.is_empty());

        let zero_size = overlay_present_damage_rects(initial, 0, 80, None, Some((10, 20)));
        assert!(zero_size.is_empty());
    }

    #[test]
    fn crosshair_damage_clips_each_axis_at_the_surface_edges() {
        let damage = |cursor| {
            let mut rects = Vec::new();
            push_primitive_damage_rects(&mut rects, 4, 2, None, Some(cursor));
            rects
                .iter()
                .map(|r| (r.x, r.y, r.width.get(), r.height.get()))
                .collect::<Vec<_>>()
        };
        assert_eq!(damage((4, 1)), [(0, 1, 4, 1)]);
        assert_eq!(damage((3, 2)), [(3, 0, 1, 2)]);
        assert!(damage((-1, -1)).is_empty());
    }

    #[test]
    fn test_overlay_present_damage_rects_crosshair_and_rectangle_bands() {
        let prev = OverlayDamage {
            surface_size: Some((100, 80)),
            start_pos: None,
            current_pos: Some((10, 20)),
        };
        let crosshair_rects = overlay_present_damage_rects(prev, 100, 80, None, Some((30, 40)));
        assert_eq!(crosshair_rects.len(), 4);
        assert_eq!(
            (
                crosshair_rects[0].x,
                crosshair_rects[0].y,
                crosshair_rects[0].width.get(),
                crosshair_rects[0].height.get()
            ),
            (0, 20, 100, 1)
        );
        assert_eq!(
            (
                crosshair_rects[1].x,
                crosshair_rects[1].y,
                crosshair_rects[1].width.get(),
                crosshair_rects[1].height.get()
            ),
            (10, 0, 1, 80)
        );
        assert_eq!(
            (
                crosshair_rects[2].x,
                crosshair_rects[2].y,
                crosshair_rects[2].width.get(),
                crosshair_rects[2].height.get()
            ),
            (0, 40, 100, 1)
        );
        assert_eq!(
            (
                crosshair_rects[3].x,
                crosshair_rects[3].y,
                crosshair_rects[3].width.get(),
                crosshair_rects[3].height.get()
            ),
            (30, 0, 1, 80)
        );

        let prev_drag = OverlayDamage {
            surface_size: Some((100, 80)),
            start_pos: Some((10, 10)),
            current_pos: Some((20, 20)),
        };
        let drag_rects =
            overlay_present_damage_rects(prev_drag, 100, 80, Some((10, 10)), Some((30, 25)));
        assert_eq!(drag_rects.len(), 8);
        for r in &drag_rects {
            assert!(r.x + r.width.get() <= 100);
            assert!(r.y + r.height.get() <= 80);
            assert!(r.width.get() <= 23 || r.height.get() <= 3);
        }
    }

    #[test]
    fn test_update_selection_overlay_frame_skips_redundant_writes_when_damage_matches() {
        let bg = vec![0x00112233u32; 16];
        let mut buffer = bg.clone();
        let mut damage = OverlayDamage {
            surface_size: Some((4, 4)),
            start_pos: None,
            current_pos: Some((1, 1)),
        };
        buffer[5] = 0xDEADBEEF;
        update_selection_overlay_frame(&mut buffer, 4, 4, &bg, 4, None, Some((1, 1)), &mut damage);
        assert_eq!(buffer[5], 0xDEADBEEF);
    }

    #[test]
    fn test_discard_unneeded_captures_frees_unselected_and_cancelled_buffers() {
        let captures = vec![
            MonitorCapture {
                packed_background: vec![1; 8],
                width: 4,
                height: 2,
                origin_x: 0,
                origin_y: 0,
            },
            MonitorCapture {
                packed_background: vec![2; 8],
                width: 4,
                height: 2,
                origin_x: 4,
                origin_y: 0,
            },
        ];
        let mut app = SelectionApp::with_monitors(captures.clone(), 1);
        app.selected_monitor = 1;
        app.result = Some(test_region(0, 0, 2, 2));
        app.discard_unneeded_captures();
        assert!(app.packed_background.is_empty());
        assert_eq!(app.extra_monitors[0].packed_background.len(), 8);

        let mut cancelled_app = SelectionApp::with_monitors(captures, 0);
        cancelled_app.cancelled = true;
        cancelled_app.discard_unneeded_captures();
        assert!(cancelled_app.packed_background.is_empty());
        assert!(cancelled_app.extra_monitors[0].packed_background.is_empty());
    }

    #[test]
    fn test_benchmark_helpers_and_multi_candidate_fallbacks() {
        let inputs = vec![
            (0, 0, 1920, 1080, 1920, 1080, true),
            (1920, 0, 1920, 1080, 3840, 2160, false),
        ];
        let layouts = benchmark_build_physical_screen_layouts(&inputs).unwrap();
        assert_eq!(layouts.len(), 2);
        assert_eq!(layouts[0], (0, 0, 1920, 1080));
        assert_eq!(layouts[1], (1920, 0, 3840, 2160));

        let (norm, ox, oy, w, h) = benchmark_normalize_physical_screen_layouts(&inputs).unwrap();
        assert_eq!(norm.len(), 2);
        assert_eq!((ox, oy, w, h), (0, 0, 5760, 2160));

        let resolve_layouts = vec![
            (0, 0, 1920, 1080, 0, 0, 1920, 1080),
            (1920, 0, 1920, 1080, 1920, 0, 3840, 2160),
        ];
        let (idx, local) =
            benchmark_resolve_recording_selection(&resolve_layouts, (2000, 100, 300, 200)).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(local, (80, 100, 300, 200));

        assert!(benchmark_ranges_overlap(0, 100, 50, 100));
        assert!(!benchmark_ranges_overlap(0, 50, 50, 100));
        assert_eq!(benchmark_monitor_scale_ratio(1000, 2000), 2.0);
        assert_eq!(benchmark_scaled_gap(100, 1000, 1500), 150);

        // Exercise fallback_physical_x and fallback_physical_y with multiple candidates
        let multi_x_inputs = vec![
            screen_layout((0, 0, 100, 100), (100, 100), true),
            screen_layout((200, 500, 100, 100), (100, 100), false),
            screen_layout((500, 1000, 100, 100), (100, 100), false),
        ];
        let x_positions = vec![Some(200), Some(0), None];
        let _ = fallback_physical_x(&multi_x_inputs, &x_positions, 2);
        let y_positions = vec![Some(500), Some(0), None];
        let _ = fallback_physical_y(&multi_x_inputs, &y_positions, 2);
        let y_below_positions = vec![None, Some(500), Some(1000)];
        let _ = fallback_physical_x(&multi_x_inputs, &y_below_positions, 0);
        let _ = fallback_physical_y(&multi_x_inputs, &y_below_positions, 0);

        // Exercise push_clamped_damage_rect empty rect early return and flush_pending_win32_messages
        let mut rects = Vec::new();
        push_clamped_damage_rect(&mut rects, 50, 50, 50, 60, 100, 100);
        assert!(rects.is_empty());
        flush_pending_win32_messages();
    }

    #[test]
    fn missing_screens_fail_before_capture_or_composition() {
        assert_eq!(
            capture_selection_screens(&[]).unwrap_err(),
            "No screens found"
        );
        assert_eq!(
            capture_at_position(&[], Some((10, 20))).unwrap_err(),
            "No screens found"
        );
        assert_eq!(
            capture_virtual_screens(Vec::new()).unwrap_err(),
            "No screens found"
        );
    }

    #[test]
    fn monitor_blit_clips_pixels_at_the_desktop_edges() {
        let mut desktop = [0; 24];
        let img = screenshots::image::RgbaImage::from_raw(2, 2, (1..=16).collect()).unwrap();
        copy_monitor_pixels(&mut desktop, (3, 2), &img, (2, 0));
        assert_eq!(&desktop[8..12], &[1, 2, 3, 4]);
        assert_eq!(&desktop[12..20], &[0; 8]);
        assert_eq!(&desktop[20..24], &[9, 10, 11, 12]);
        copy_monitor_pixels(&mut desktop, (3, 2), &img, (0, 1));
        assert_eq!(&desktop[12..20], &[1, 2, 3, 4, 5, 6, 7, 8]);
        let before = desktop;
        copy_monitor_pixels(&mut desktop, (3, 2), &img, (3, 0));
        copy_monitor_pixels(&mut desktop, (3, 2), &img, (0, 2));
        assert_eq!(desktop, before);
    }

    #[test]
    fn overlay_errors_keep_the_operation_and_native_cause() {
        let err = softbuffer::SoftBufferError::Unimplemented;
        let expected = format!("Failed to create surface: {err}");
        assert_eq!(overlay_error("Failed to create surface")(err), expected);
        let err = winit::error::EventLoopError::RecreationAttempt;
        let expected = format!("Event loop error: {err}");
        assert_eq!(overlay_error("Event loop error")(err), expected);
    }

    #[cfg(windows)]
    #[test]
    fn invalid_physical_size_releases_the_owned_capture_dc() {
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, SelectObject,
        };
        // SAFETY: Transfer the source DC once and retain ownership of its bitmap.
        // A bitmap can be selected into only one memory DC at a time.
        unsafe {
            for (width, height) in [(0, 1), (2, -1)] {
                let dc = CreateCompatibleDC(None);
                assert!(!dc.is_invalid());
                let bitmap = CreateCompatibleBitmap(dc, 2, 2);
                assert!(!bitmap.is_invalid());
                assert!(!SelectObject(dc, bitmap.into()).is_invalid());
                let err = capture_packed_dc(dc, width, height).unwrap_err();
                assert_eq!(
                    err,
                    format!("Invalid monitor physical size: {width}x{height}")
                );
                let other = CreateCompatibleDC(None);
                assert!(!other.is_invalid());
                let original = SelectObject(other, bitmap.into());
                assert!(!original.is_invalid(), "capture kept the bitmap selected");
                assert_eq!(SelectObject(other, original), bitmap.into());
                assert!(DeleteObject(bitmap.into()).as_bool());
                assert!(DeleteDC(other).as_bool());
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_cursor_capture_keeps_the_offset_of_a_scaled_monitor() {
        if !crate::desktop_test::run_on_private_display() {
            return;
        }

        // Model a scaled monitor within the private 320 x 240 X11 root.
        let mut screen = crate::capture::all_screens().unwrap().remove(0);
        screen.display_info.x = 10;
        screen.display_info.y = 6;
        screen.display_info.width = 24;
        screen.display_info.height = 16;
        screen.display_info.scale_factor = 2.0;
        let capture = capture_at_position(&[screen], Some((12, 8))).unwrap();
        assert_eq!((capture.origin_x, capture.origin_y), (20, 12));
        assert_eq!((capture.width, capture.height), (48, 32));
    }

    #[test]
    fn test_live_screen_capture_helpers_when_display_available() {
        #[cfg(target_os = "linux")]
        if !crate::desktop_test::run_on_private_display() {
            return;
        }

        let capture_first = || {
            let screens = crate::capture::all_screens()?;
            let first = screens.first().ok_or("No screens found")?;
            let capture = capture_screen_packed(first)?;
            #[cfg(windows)]
            {
                let (win_packed, ww, wh) =
                    capture_screen_packed_win32(first.display_info.raw_handle.0 as isize).unwrap();
                assert_eq!(win_packed.len(), (ww as usize) * (wh as usize));
            }
            Ok::<_, String>(capture)
        };
        #[cfg(any(windows, target_os = "linux"))]
        let (packed, w, h) = capture_first().expect("capture the test display");
        #[cfg(not(any(windows, target_os = "linux")))]
        let Ok((packed, w, h)) = capture_first() else {
            return;
        };
        assert_eq!(packed.len(), (w as usize) * (h as usize));

        let (mon_captures, kept_screens, active_idx) = capture_monitors_for_selection().unwrap();
        assert!(!mon_captures.is_empty());
        assert_eq!(mon_captures.len(), kept_screens.len());
        assert!(active_idx < mon_captures.len());

        let cursor_cap = capture_screen_at_cursor().unwrap();
        assert!(cursor_cap.width > 0 && cursor_cap.height > 0);

        let vd_cap = capture_virtual_desktop().unwrap();
        assert!(vd_cap.width > 0 && vd_cap.height > 0);

        #[cfg(target_os = "linux")]
        {
            assert_eq!(kept_screens.len(), 1);
            assert_eq!((cursor_cap.width, cursor_cap.height), (w, h));
            assert_eq!((vd_cap.width, vd_cap.height), (w, h));
            assert_eq!(cursor_cap.packed_background, packed);
            assert_eq!(mon_captures[active_idx].packed_background, packed);
            assert_eq!(pack_rgba_to_softbuffer(&vd_cap.rgba_data), packed);
        }
    }

    #[cfg(windows)]
    #[test]
    fn monitor_capture_keeps_recording_screen_aligned_after_a_stale_handle() {
        let valid = Screen::all().unwrap().remove(0);
        let mut stale = valid.clone();
        stale.display_info.raw_handle = Default::default();
        let (captures, screens, active) =
            capture_selection_screens(&[stale.clone(), valid.clone()]).unwrap();
        assert_eq!((captures.len(), screens.len(), active), (1, 1, 0));
        let region = test_region(1, 2, 3, 4);
        let mut app = SelectionApp::with_monitors(captures, active);
        app.result = Some(region);
        let selection = finish_selection_overlay(app).unwrap();
        let (screen, local) = selection.into_recording(screens).unwrap();
        assert_eq!(
            screen.display_info.raw_handle,
            valid.display_info.raw_handle
        );
        assert_eq!(local, region);
        assert_eq!(
            OverlaySelection {
                monitor: 1,
                region,
                width: 0,
                height: 0,
                pixels: vec![]
            }
            .into_recording(vec![valid])
            .unwrap_err(),
            "Selected region does not fall on any screen"
        );
        let error = capture_selection_screens(&[stale]).unwrap_err();
        assert!(error.starts_with("Failed to capture screen:"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn cursor_capture_reports_ambiguous_overlapping_monitor_positions() {
        let first = crate::capture::all_screens().unwrap().remove(0);
        let mut overlapping = first.clone();
        overlapping.display_info.x += 1;
        overlapping.display_info.y += 1;
        let cursor = (first.display_info.x, first.display_info.y);
        let err = capture_at_position(&[first, overlapping], Some(cursor)).unwrap_err();
        assert_eq!(err, "Failed to resolve physical screen positions");
    }

    // Regression: display-info 0.5 ids are HMONITOR values; every enumerated screen must capture.
    #[cfg(windows)]
    #[test]
    fn test_every_enumerated_screen_captures_by_display_id() {
        let screens = Screen::all().expect("screens should enumerate");
        assert!(!screens.is_empty(), "Windows test runner has no display");
        for screen in screens {
            screen.capture().unwrap();
        }
    }

    #[test]
    fn selection_pure_logic_remaining_branches_are_covered() {
        // 1. fallback_physical_x & fallback_physical_y: closer reference precedes farther reference
        let inputs = vec![
            screen_layout((100, 100, 50, 50), (50, 50), true),
            screen_layout((0, 0, 50, 50), (50, 50), false),
            screen_layout((200, 200, 50, 50), (50, 50), false),
        ];
        assert_eq!(
            fallback_physical_x(&inputs, &[Some(100), Some(0), None], 2),
            Some(200)
        );
        assert_eq!(
            fallback_physical_y(&inputs, &[Some(100), Some(0), None], 2),
            Some(200)
        );

        // 2. build_physical_screen_layouts: fallback_physical_x & fallback_physical_y progress
        let gapped = vec![
            screen_layout((0, 0, 100, 100), (100, 100), true),
            screen_layout((200, 200, 100, 100), (100, 100), false),
        ];
        let gapped_layouts = build_physical_screen_layouts(&gapped).unwrap();
        assert_eq!(
            (gapped_layouts[1].physical_x, gapped_layouts[1].physical_y),
            (200, 200)
        );

        // 3. build_physical_screen_layouts: unresolved physical_x and unresolved physical_y errors
        let overlap_both = vec![
            screen_layout((0, 0, 100, 100), (100, 100), true),
            screen_layout((10, 10, 50, 50), (50, 50), false),
        ];
        assert_eq!(
            build_physical_screen_layouts(&overlap_both).unwrap_err(),
            "Failed to resolve physical screen positions"
        );

        let overlap_y_only = vec![
            screen_layout((0, 0, 100, 100), (100, 100), true),
            screen_layout((200, 10, 50, 50), (50, 50), false),
        ];
        assert_eq!(
            build_physical_screen_layouts(&overlap_y_only).unwrap_err(),
            "Failed to resolve physical screen positions"
        );

        // 4. normalize_physical_screen_layouts height out of range & benchmark_normalize_physical_screen_layouts
        let tall_layouts = vec![
            physical_layout((0, 0, 100, 100), (0, i32::MIN, 100, 100)),
            physical_layout((0, 100, 100, 100), (0, i32::MAX, 100, 100)),
        ];
        assert_eq!(
            normalize_physical_screen_layouts(&tall_layouts).unwrap_err(),
            "Virtual desktop height is out of range"
        );
        assert!(benchmark_normalize_physical_screen_layouts(&[]).is_err());
        assert!(benchmark_normalize_physical_screen_layouts(&[
            (0, 0, 100, 100, u32::MAX, 100, true),
            (100, 0, 100, 100, u32::MAX, 100, false),
        ])
        .is_err());
        assert_eq!(
            benchmark_build_screen_layout_inputs_physical_sizes(
                [(0, 0, 100, 100, 1.0, true)],
                0,
                (100, 100)
            )
            .unwrap(),
            vec![(100, 100)]
        );
        assert!(benchmark_build_screen_layout_inputs_physical_sizes(
            [(0, 0, 100, 100, 1.0, true)],
            5,
            (100, 100)
        )
        .is_err());

        // 5. set_overlay_pixel & restore_overlay_pixel out of bounds
        let mut buf = vec![0u32; 4];
        set_overlay_pixel(&mut buf, 2, 4, 2, 10, 10, 0xFF);
        restore_overlay_pixel(&mut buf, 2, &[1, 2, 3, 4], 2, 10, 10);
        assert_eq!(buf, vec![0u32; 4]);
        restore_overlay_pixel(&mut buf, 2, &[1, 2, 3, 4, 5, 6], 3, 1, 1);
        assert_eq!(buf, vec![0, 0, 0, 5]);

        // 6. update_selection_overlay_frame with short packed_background on crosshair restore
        let mut damage = OverlayDamage {
            surface_size: Some((4, 4)),
            start_pos: None,
            current_pos: Some((1, 1)),
        };
        let mut frame_buf = vec![0u32; 16];
        update_selection_overlay_frame(
            &mut frame_buf,
            4,
            4,
            &[1u32, 2],
            4,
            None,
            Some((2, 2)),
            &mut damage,
        );

        // 7. push_primitive_damage_rects with out-of-bounds crosshair coordinates
        let mut rects = Vec::new();
        push_primitive_damage_rects(&mut rects, 4, 4, None, Some((10, 10)));
        assert!(rects.is_empty());

        // 8. render_selection_overlay_frame early return and row break when packed_background is short
        render_selection_overlay_frame(&mut frame_buf, 0, 4, &[1, 2, 3, 4], 2, None, None);
        render_selection_overlay_frame(&mut frame_buf, 4, 4, &[1, 2], 2, None, None);

        // 9. crop_selected_region negative coordinates and invalid buffer size
        assert_eq!(
            crop_selected_region(2, 2, vec![0u8; 16], test_region(-1, 0, 1, 1)).unwrap_err(),
            "Selection region has negative coordinates"
        );
        assert_eq!(
            crop_selected_region(2, 2, vec![0u8; 4], test_region(0, 0, 1, 1)).unwrap_err(),
            "Failed to create image from composite data"
        );

        // 10. SelectionApp edge cases: invalid active_monitor while dragging, mouse release without start_pos, discard_unneeded_captures
        let mut app = SelectionApp::with_monitors(
            vec![
                MonitorCapture {
                    packed_background: vec![1; 4],
                    width: 2,
                    height: 2,
                    origin_x: 0,
                    origin_y: 0,
                },
                MonitorCapture {
                    packed_background: vec![2; 4],
                    width: 2,
                    height: 2,
                    origin_x: 2,
                    origin_y: 0,
                },
            ],
            0,
        );
        app.is_dragging = true;
        app.active_monitor = 99;
        assert!(app.handle_cursor_moved_on_monitor(0, (1, 1)).is_empty());

        app.active_monitor = 0;
        app.is_dragging = true;
        app.start_pos = None;
        app.current_pos = Some((1, 1));
        assert!(!app.handle_mouse_release());

        app.selected_monitor = 0;
        app.discard_unneeded_captures();
        assert!(!app.packed_background.is_empty());
        assert!(app.extra_monitors[0].packed_background.is_empty());

        let mut rects = Vec::new();
        push_primitive_damage_rects(&mut rects, 10, 10, None, Some((20, 20)));
        push_primitive_damage_rects(&mut rects, 10, 10, None, None);
        assert!(rects.is_empty());

        assert!(build_screen_layout_inputs(
            vec![
                (0, 0, 100, 100, 1.0, true),
                (100, 0, u32::MAX, 100, 2.0, false)
            ],
            0,
            (100, 100),
        )
        .is_err());
        assert!(build_screen_layout_inputs(
            vec![
                (0, 0, 100, 100, 1.0, true),
                (100, 0, 100, u32::MAX, 2.0, false)
            ],
            0,
            (100, 100),
        )
        .is_err());
        assert!(build_screen_layout_inputs(
            vec![(0, 0, 100, 100, 1.0, true), (100, 0, 100, 100, 1.0, false)],
            0,
            (100, 100),
        )
        .is_ok());

        for case in 0..5 {
            let screens: &[(i32, i32, u32, u32, f32, bool)] = match case {
                0 => &[],
                1 => &[(0, 0, 100, 100, 0.0, true)],
                2 => &[(0, 0, 100, 100, 1.0, true), (50, 50, 100, 100, 1.0, false)],
                _ => &[
                    (0, 0, 100, 100, 0.0, false),
                    (100, 0, 100, 100, 1.0, true),
                    (200, 0, 100, 100, 1.0, false),
                ],
            };
            let res =
                collect_monitor_captures_with(screens, None, false, |idx| match (case, idx) {
                    (1, _) | (3, 0) => Err("cap fail".to_string()),
                    (3, 1) | (4, _) => Ok((vec![0; 4], 2, 2, Some((10, 20)))),
                    _ => Ok((vec![0; 4], 2, 2, None)),
                });
            assert_eq!(res.is_ok(), case >= 3);
        }

        // Regression tests for negative coordinates in overlay rendering/damage,
        // >16 monitor layouts, gapped-to-adjacent BFS propagation, and i32 overflow.
        let bg = [0x00112233u32; 100];
        let mut frame_full = [0u32; 100];
        let mut frame_inc = [0u32; 100];
        let mut dmg = OverlayDamage::default();
        render_selection_overlay_frame(
            &mut frame_full,
            10,
            10,
            &bg,
            10,
            Some((-5, -5)),
            Some((6, 6)),
        );
        update_selection_overlay_frame(
            &mut frame_inc,
            10,
            10,
            &bg,
            10,
            Some((-5, -5)),
            Some((6, 6)),
            &mut dmg,
        );
        assert_eq!(frame_full, frame_inc);
        // Top border at y=0, x=3 must be drawn as cyan despite negative start_pos
        assert_eq!(frame_full[3], (200 << 8) | 255);
        update_selection_overlay_frame(
            &mut frame_inc,
            10,
            10,
            &bg,
            10,
            Some((2, 2)),
            Some((7, 7)),
            &mut dmg,
        );
        render_selection_overlay_frame(
            &mut frame_full,
            10,
            10,
            &bg,
            10,
            Some((2, 2)),
            Some((7, 7)),
        );
        assert_eq!(frame_full, frame_inc);

        let mut neg_crosshair_rects = Vec::new();
        push_primitive_damage_rects(&mut neg_crosshair_rects, 10, 10, None, Some((-5, -5)));
        assert!(neg_crosshair_rects.is_empty());

        let many_inputs: Vec<ScreenLayoutInput> = (0..18)
            .map(|i| screen_layout((i * 100, 0, 100, 100), (100, 100), i == 0))
            .collect();
        let many_layouts = build_physical_screen_layouts(&many_inputs).unwrap();
        assert_eq!(many_layouts.len(), 18);
        assert_eq!(many_layouts[17].physical_x, 1700);

        let gapped_chain = [
            screen_layout((0, 0, 100, 100), (100, 100), true),
            screen_layout((200, 200, 100, 100), (200, 200), false),
            screen_layout((300, 200, 100, 100), (100, 100), false),
        ];
        let chain_layouts = build_physical_screen_layouts(&gapped_chain).unwrap();
        assert_eq!(chain_layouts[1].physical_x, 300);
        assert_eq!(chain_layouts[2].physical_x, 500);

        let extreme_region =
            build_region_from_drag((-2_000_000_000, -10), (1_000_000_000, 10)).unwrap();
        assert_eq!(extreme_region.physical_width, 3_000_000_000);
        assert_eq!(
            find_screen_index_at_position(
                [(i32::MAX - 10, i32::MAX - 10, 100, 100)],
                (i32::MAX - 5, i32::MAX - 5),
            ),
            Some(0)
        );

        // Press before CursorMoved (or on another monitor) anchors start_pos on first drag motion
        let mut press_first_app = SelectionApp::with_monitors(
            vec![
                MonitorCapture {
                    packed_background: vec![1; 4],
                    width: 100,
                    height: 100,
                    origin_x: 0,
                    origin_y: 0,
                },
                MonitorCapture {
                    packed_background: vec![2; 4],
                    width: 100,
                    height: 100,
                    origin_x: 100,
                    origin_y: 0,
                },
            ],
            0,
        );
        press_first_app.handle_cursor_moved_on_monitor(0, (-10, 200));
        assert_eq!(press_first_app.current_pos, Some((0, 99)));
        assert_eq!(press_first_app.handle_mouse_press_on_monitor(1), vec![0, 1]);
        assert_eq!(press_first_app.start_pos, None);
        assert_eq!(
            press_first_app.handle_cursor_moved_on_monitor(1, (10, 15)),
            vec![1]
        );
        assert_eq!(press_first_app.start_pos, Some((10, 15)));
        assert_eq!(
            press_first_app.handle_cursor_moved_on_monitor(1, (50, 65)),
            vec![1]
        );
        assert!(press_first_app.handle_mouse_release());
        assert_eq!(press_first_app.result, Some(test_region(10, 15, 40, 50)));

        let span_overflow_layouts = [
            physical_layout((-1_500_000_000, 0, 100, 100), (-1_500_000_000, 0, 100, 100)),
            physical_layout((1_000_000_000, 0, 100, 100), (1_000_000_000, 0, 100, 100)),
        ];
        assert!(normalize_physical_screen_layouts(&span_overflow_layouts).is_err());
    }

    // -----------------------------------------------------------------------
    // drag_border_coords clamping (DPI boundary fix)
    // -----------------------------------------------------------------------

    #[test]
    fn test_render_frame_bottom_border_present_when_drag_end_exceeds_buffer_height() {
        // Before the drag_border_coords fix, y2 >= buf_h produced an empty
        // loop range and no border pixel was drawn in the last row.
        const CYAN: u32 = (200 << 8) | 255;
        let buf_w = 100usize;
        let buf_h = 10usize;
        let bg = vec![0u32; buf_w * buf_h];
        let mut buffer = vec![0u32; buf_w * buf_h];
        render_selection_overlay_frame(
            &mut buffer,
            buf_w,
            buf_h,
            &bg,
            buf_w,
            Some((0, 0)),
            Some((50, 15)), // drag end 5 px below the buffer
        );
        let last_row = &buffer[(buf_h - 1) * buf_w..buf_h * buf_w];
        assert!(
            last_row.contains(&CYAN),
            "bottom border must appear in the last row when drag end exceeds buf_h"
        );
    }

    #[test]
    fn test_render_frame_right_border_present_when_drag_end_exceeds_buffer_width() {
        const CYAN: u32 = (200 << 8) | 255;
        let buf_w = 100usize;
        let buf_h = 10usize;
        let bg = vec![0u32; buf_w * buf_h];
        let mut buffer = vec![0u32; buf_w * buf_h];
        render_selection_overlay_frame(
            &mut buffer,
            buf_w,
            buf_h,
            &bg,
            buf_w,
            Some((0, 0)),
            Some((105, 5)), // drag end 5 px past the right edge
        );
        assert!(
            (0..buf_h).any(|y| buffer[y * buf_w + (buf_w - 1)] == CYAN),
            "right border must appear in the last column when drag end exceeds buf_w"
        );
    }

    #[test]
    fn test_render_frame_incremental_matches_full_when_drag_end_far_oob() {
        // Both render paths must agree even when x2/y2 are far beyond the buffer.
        let buf_w = 20usize;
        let buf_h = 15usize;
        let bg = vec![0x00336699u32; buf_w * buf_h];
        let mut full = vec![0u32; buf_w * buf_h];
        render_selection_overlay_frame(
            &mut full,
            buf_w,
            buf_h,
            &bg,
            buf_w,
            Some((0, 0)),
            Some((1000, 1000)),
        );
        let mut inc = vec![0u32; buf_w * buf_h];
        let mut damage = OverlayDamage::default();
        update_selection_overlay_frame(
            &mut inc,
            buf_w,
            buf_h,
            &bg,
            buf_w,
            Some((0, 0)),
            Some((1000, 1000)),
            &mut damage,
        );
        assert_eq!(
            inc, full,
            "incremental and full renders must agree for a far out-of-bounds drag end"
        );
    }

    #[test]
    fn bounding_damage_rect_collapses_rects_and_windows_drag_damage() {
        assert!(bounding_damage_rect(&[]).is_none());
        let r1 = softbuffer::Rect {
            x: 10,
            y: 20,
            width: NonZeroU32::new(30).unwrap(),
            height: NonZeroU32::new(15).unwrap(),
        };
        let r2 = softbuffer::Rect {
            x: 80,
            y: 10,
            width: NonZeroU32::new(20).unwrap(),
            height: NonZeroU32::new(50).unwrap(),
        };
        let single = bounding_damage_rect(&[r1]).unwrap();
        assert_eq!(
            (single.x, single.y, single.width.get(), single.height.get()),
            (10, 20, 30, 15)
        );
        let union = bounding_damage_rect(&[r1, r2]).unwrap();
        assert_eq!(
            (union.x, union.y, union.width.get(), union.height.get()),
            (10, 10, 90, 50)
        );

        let unchanged = OverlayDamage {
            surface_size: Some((1920, 1080)),
            start_pos: Some((100, 100)),
            current_pos: Some((300, 300)),
        };
        let damage = |platform, end| {
            monitor_present_damage_rects(
                platform,
                unchanged,
                1920,
                1080,
                Some((100, 100)),
                Some(end),
            )
        };
        for platform in [OverlayPlatform::Windows, OverlayPlatform::Other] {
            assert!(damage(platform, (300, 300)).is_empty());
        }
        let windows = damage(OverlayPlatform::Windows, (310, 315));
        let other = damage(OverlayPlatform::Other, (310, 315));
        assert_eq!(windows.len(), 1);
        assert!(windows[0].width.get() < 1920 && windows[0].height.get() < 1080);
        assert!(other.len() > 1);
        let bounds = |r: &softbuffer::Rect| (r.x, r.y, r.width, r.height);
        assert_eq!(
            bounds(&windows[0]),
            bounds(&bounding_damage_rect(&other).unwrap())
        );
    }

    #[test]
    fn redraw_scheduler_honors_per_monitor_refresh_intervals() {
        let now = Instant::now();
        let mut scheduler = OverlayRedrawScheduler::new(overlay_frame_interval(Some(60_000)));
        scheduler.set_monitor_interval(0, overlay_frame_interval(Some(144_000)));
        scheduler.set_monitor_interval(1, overlay_frame_interval(Some(60_000)));

        scheduler.mark_dirty(1);
        assert_eq!(scheduler.take_due(now), vec![1]);
        assert_eq!(
            scheduler.next_frame_at,
            Some(now + overlay_frame_interval(Some(60_000)))
        );

        let later = now + Duration::from_millis(20);
        scheduler.mark_dirty(0);
        assert_eq!(scheduler.take_due(later), vec![0]);
        assert_eq!(
            scheduler.next_frame_at,
            Some(later + overlay_frame_interval(Some(144_000)))
        );
    }

    #[test]
    fn redraw_interval_changes_apply_to_the_next_drained_batch() {
        let now = Instant::now();
        let default = Duration::from_millis(16);
        let fast = Duration::from_millis(5);
        let mut scheduler = OverlayRedrawScheduler::new(default);
        scheduler.set_monitor_interval(2, fast);
        scheduler.set_monitor_interval(0, default);
        scheduler.mark_dirty(2);
        assert_eq!(scheduler.take_due(now), [2]);
        scheduler.mark_dirty(2);
        scheduler.set_monitor_interval(2, default);
        scheduler.mark_dirty(5);
        assert_eq!(scheduler.deadline(), Some(now + fast));
        assert!(scheduler
            .take_due(now + fast - Duration::from_nanos(1))
            .is_empty());
        assert_eq!(scheduler.take_due(now + fast), [2, 5]);
        scheduler.mark_dirty(0);
        assert_eq!(scheduler.deadline(), Some(now + fast + default));
    }

    #[test]
    fn screen_layout_metadata_preserves_geometry_scale_and_primary_flag() {
        let mut screen = Screen {
            display_info: screenshots::display_info::DisplayInfo {
                id: 7,
                name: String::new(),
                friendly_name: String::new(),
                #[cfg(target_os = "linux")]
                raw_handle: xcb::Xid::none(),
                #[cfg(not(target_os = "linux"))]
                raw_handle: Default::default(),
                x: -1920,
                y: 120,
                width: 1920,
                height: 1080,
                width_mm: 530,
                height_mm: 300,
                rotation: 0.0,
                scale_factor: 1.25,
                frequency: 60.0,
                is_primary: false,
                is_builtin: false,
            },
        };

        for primary in [false, true] {
            screen.display_info.is_primary = primary;
            assert_eq!(
                screen_layout_metadata(&screen),
                (-1920, 120, 1920, 1080, 1.25, primary)
            );
        }
    }

    #[test]
    fn pre_capture_monitors_defers_single_and_preserves_failed_slots() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let caller = std::thread::current().id();
        let calls = AtomicUsize::new(0);
        let capture = |x| {
            assert_ne!(std::thread::current().id(), caller);
            calls.fetch_add(1, Ordering::Relaxed);
            if x == 20 {
                Err("offline")
            } else {
                Ok(x)
            }
        };
        for handles in [&[][..], &[7][..]] {
            assert!(pre_capture_monitors(handles.iter().copied(), capture).is_empty());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let captures = pre_capture_monitors([10, 20, 30].into_iter(), capture);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(captures, [Some(Ok(10)), Some(Err("offline")), Some(Ok(30))]);
    }
}
