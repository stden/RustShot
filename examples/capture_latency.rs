//! Repeatable real capture-to-clipboard measurements.

use clap::{Parser, ValueEnum};
use rustshot::latency::{copy_image_to_clipboard, summarize, Phase, PhaseTimings, RequestTimer};
use rustshot::selection::{capture_screen_packed, crop_packed_region, Region};
use screenshots::Screen;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Size {
    #[value(name = "1080p")]
    FullHd,
    #[value(name = "4k")]
    UltraHd,
    Both,
}

impl Size {
    fn dimensions(self) -> &'static [(u32, u32)] {
        match self {
            Self::FullHd => &[(1920, 1080)],
            Self::UltraHd => &[(3840, 2160)],
            Self::Both => &[(1920, 1080), (3840, 2160)],
        }
    }
}

#[derive(Debug, Parser)]
#[command(about = "Measure real Windows capture requests through clipboard completion")]
struct Args {
    #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u32).range(1..))]
    samples: u32,
    #[arg(long, default_value_t = 20)]
    warmup: u32,
    #[arg(long, value_enum, default_value = "both")]
    size: Size,
    #[arg(long, default_value_t = 0)]
    screen: usize,
}

fn fixed_region(captured: (u32, u32), requested: (u32, u32)) -> Result<Region, String> {
    if captured.0 < requested.0 || captured.1 < requested.1 {
        return Err(format!(
            "Requested {}x{} physical pixels, but screen capture is only {}x{}; choose a larger monitor or change its resolution",
            requested.0, requested.1, captured.0, captured.1
        ));
    }
    Ok(Region {
        physical_x: 0,
        physical_y: 0,
        physical_width: requested.0,
        physical_height: requested.1,
    })
}

#[cfg(windows)]
fn enable_physical_coordinates() -> Result<(), String> {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    // SAFETY: The harness calls this once, before enumerating monitors or making
    // any windows. Failure aborts rather than mixing logical and physical pixels.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
        .map_err(|e| format!("Failed to enable per-monitor DPI awareness: {e}"))
}

#[cfg(not(windows))]
fn enable_physical_coordinates() -> Result<(), String> {
    Err("The capture latency harness requires a Windows desktop session".to_string())
}

fn capture_request(
    screen_index: usize,
    dimensions: (u32, u32),
) -> Result<(PhaseTimings, (u32, u32)), String> {
    // Start immediately at request dispatch; no monitor or clipboard handles are
    // cached between requests. The same operations are used by native selection.
    let mut timer = RequestTimer::new(true);
    let screen = timer.measure(Phase::Dispatch, || {
        let screens = Screen::all().map_err(|e| format!("Failed to get screens: {e}"))?;
        screens
            .into_iter()
            .nth(screen_index)
            .ok_or_else(|| format!("Screen index {screen_index} is unavailable"))
    })?;
    let (pixels, width, height) =
        timer.measure(Phase::Capture, || capture_screen_packed(&screen))?;
    let image = timer.measure(Phase::Prepare, || {
        let region = fixed_region((width, height), dimensions)?;
        crop_packed_region(width, height, &pixels, region)
    })?;
    timer.measure(Phase::Clipboard, || {
        let mut clipboard =
            arboard::Clipboard::new().map_err(|e| format!("Failed to access clipboard: {e}"))?;
        copy_image_to_clipboard(&mut clipboard, image)
    })?;
    Ok((timer.finish().expect("timing is enabled"), (width, height)))
}

fn report(name: &str, durations: &[std::time::Duration]) {
    let summary = summarize(durations).expect("sample count is positive");
    println!(
        "{name:<17} {:>12.3} {:>12.3} {:>12.3}",
        summary.p50.as_secs_f64() * 1000.0,
        summary.p95.as_secs_f64() * 1000.0,
        summary.worst.as_secs_f64() * 1000.0,
    );
}

fn run() -> Result<(), String> {
    let args = Args::parse();
    enable_physical_coordinates()?;
    println!("Capture-request to clipboard; all durations in milliseconds.");
    for &dimensions in args.size.dimensions() {
        for _ in 0..args.warmup {
            capture_request(args.screen, dimensions)?;
        }
        let mut samples = Vec::with_capacity(args.samples as usize);
        let mut captured = (0, 0);
        for _ in 0..args.samples {
            let (sample, physical_size) = capture_request(args.screen, dimensions)?;
            if !samples.is_empty() && captured != physical_size {
                return Err("Monitor dimensions changed during measurement; rerun with a stable display configuration".to_string());
            }
            captured = physical_size;
            samples.push(sample);
        }
        println!(
            "\nRegion {}x{}, monitor capture {}x{}, screen {}, warmup {}, samples {}",
            dimensions.0,
            dimensions.1,
            captured.0,
            captured.1,
            args.screen,
            args.warmup,
            samples.len()
        );
        println!(
            "{:<17} {:>12} {:>12} {:>12}",
            "phase", "p50 ms", "p95 ms", "worst ms"
        );
        for phase in Phase::ALL {
            let durations: Vec<_> = samples
                .iter()
                .map(|sample| sample.duration(phase))
                .collect();
            report(phase.name(), &durations);
        }
        let totals: Vec<_> = samples.iter().map(|sample| sample.total).collect();
        report("total", &totals);
        if dimensions == (1920, 1080) {
            let p95 = summarize(&totals).unwrap().p95;
            println!(
                "Initial 1080p p95 goal <100 ms: {}",
                if p95 < std::time::Duration::from_millis(100) {
                    "met"
                } else {
                    "not met"
                }
            );
        }
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Capture latency measurement failed: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn fixed_region_rejects_a_screen_smaller_than_the_requested_case() {
        let error = fixed_region((1920, 1080), (3840, 2160)).unwrap_err();
        assert!(error.contains("3840x2160"));
        assert!(error.contains("1920x1080"));
    }

    #[test]
    fn fixed_region_uses_exact_physical_dimensions() {
        let region = fixed_region((3840, 2160), (1920, 1080)).unwrap();
        assert_eq!((region.physical_x, region.physical_y), (0, 0));
        assert_eq!(
            (region.physical_width, region.physical_height),
            (1920, 1080)
        );
    }

    #[test]
    fn harness_defaults_define_a_repeatable_sample_set() {
        let args = Args::try_parse_from(["capture_latency"]).unwrap();
        assert_eq!(args.samples, 200);
        assert_eq!(args.warmup, 20);
        assert_eq!(args.size, Size::Both);
        assert_eq!(args.screen, 0);
        assert!(Args::try_parse_from(["capture_latency", "--samples", "0"]).is_err());
        assert!(Args::try_parse_from(["capture_latency", "--size", "720p"]).is_err());
    }
}
