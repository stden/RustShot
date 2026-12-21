//! GUI-free measurements of the production overlay packer and renderer.
//! Run with `cargo run --release --example overlay_budget -- [samples] [warmups]`.

use rustshot::selection::{
    overlay_packed_cache_bytes, pack_rgba_to_softbuffer, update_selection_overlay_frame,
    OverlayDamage,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    sorted[(sorted.len() * percent).div_ceil(100) - 1]
}

fn measure(label: &str, warmups: usize, samples: usize, mut redraw: impl FnMut()) {
    for _ in 0..warmups {
        redraw();
    }
    let mut elapsed = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        redraw();
        elapsed.push(start.elapsed());
    }
    elapsed.sort_unstable();
    println!(
        "{label}: samples={samples} warmups={warmups} p50_ms={:.6} p95_ms={:.6} worst_ms={:.6}",
        percentile(&elapsed, 50).as_secs_f64() * 1000.0,
        percentile(&elapsed, 95).as_secs_f64() * 1000.0,
        percentile(&elapsed, 100).as_secs_f64() * 1000.0,
    );
}

fn main() -> Result<(), String> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.len() > 2 {
        return Err("usage: overlay_budget [samples] [warmups]".to_string());
    }
    let samples = arguments
        .first()
        .map(|value| value.parse::<usize>())
        .transpose()
        .map_err(|_| "samples must be a positive integer")?
        .unwrap_or(200);
    let warmups = arguments
        .get(1)
        .map(|value| value.parse::<usize>())
        .transpose()
        .map_err(|_| "warmups must be a nonnegative integer")?
        .unwrap_or(20);
    if samples == 0 {
        return Err("samples must be a positive integer".to_string());
    }

    println!("Pure CPU redraw target: <16.7 ms for 60 FPS; excludes OS buffer presentation.");
    for (name, src_w, src_h, width, height) in [
        ("4k", 3840usize, 2160usize, 3840usize, 2160usize),
        ("mixed_dpi_125pct", 3840, 2160, 3072, 1728),
        ("surface_resized", 3840, 2160, 3840, 1800),
    ] {
        let expected_cache = overlay_packed_cache_bytes(src_w, src_h).unwrap();
        let expected_frame = overlay_packed_cache_bytes(width, height).unwrap();
        let rgba = vec![0x99; expected_cache];
        let packed = pack_rgba_to_softbuffer(&rgba);
        let mut buffer = vec![0; width * height];
        println!(
            "{name}: image={src_w}x{src_h} surface={width}x{height} \
             cache_expected_bytes={expected_cache} cache_capacity_pixels={} cache_allocated_bytes={} \
             frame_expected_bytes={expected_frame} frame_allocated_bytes={} source_rgba_allocated_bytes={}",
            packed.capacity(),
            packed.capacity() * size_of::<u32>(),
            buffer.capacity() * size_of::<u32>(),
            rgba.capacity(),
        );

        for (primitive, start_pos) in [("crosshair", None), ("drag", Some((100, 100)))] {
            let mut damage = OverlayDamage::default();
            let mut toggle = false;
            // Initialize the frame before measuring the incremental hot path.
            update_selection_overlay_frame(
                &mut buffer,
                width,
                height,
                &packed,
                src_w,
                start_pos,
                Some((width as i32 - 100, height as i32 - 100)),
                &mut damage,
            );
            measure(&format!("{primitive}_{name}"), warmups, samples, || {
                toggle = !toggle;
                let offset = i32::from(toggle);
                update_selection_overlay_frame(
                    black_box(&mut buffer),
                    width,
                    height,
                    black_box(&packed),
                    src_w,
                    start_pos,
                    Some((width as i32 - 100 + offset, height as i32 - 100 + offset)),
                    &mut damage,
                );
                black_box(&buffer);
            });
        }

        // A replacement cache is packed from RGBA, then invalidated damage
        // forces a full-frame copy. Time includes allocation and deallocation.
        drop(packed);
        let mut rebuilt_capacity = 0;
        measure(&format!("cache_rebuild_{name}"), warmups, samples, || {
            let rebuilt = pack_rgba_to_softbuffer(black_box(&rgba));
            rebuilt_capacity = rebuilt.capacity();
            let mut damage = OverlayDamage::default();
            update_selection_overlay_frame(
                black_box(&mut buffer),
                width,
                height,
                black_box(&rebuilt),
                src_w,
                None,
                Some((width as i32 / 2, height as i32 / 2)),
                &mut damage,
            );
            black_box(&buffer);
        });
        println!(
            "cache_rebuild_{name}: cache_capacity_pixels={rebuilt_capacity} cache_allocated_bytes={}",
            rebuilt_capacity * size_of::<u32>(),
        );
    }

    let packed = vec![0x0033_6699; 3840 * 2160];
    let mut buffer = vec![0; packed.len()];
    let mut damage = OverlayDamage::default();
    let mut toggle = false;
    measure("surface_dimension_change_4k", warmups, samples, || {
        toggle = !toggle;
        let height = if toggle { 2160 } else { 1800 };
        update_selection_overlay_frame(
            black_box(&mut buffer[..3840 * height]),
            3840,
            height,
            black_box(&packed),
            3840,
            None,
            Some((1920, 900)),
            &mut damage,
        );
        black_box(&buffer);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_uses_nearest_rank_for_sorted_measurements() {
        let samples: Vec<_> = (1..=20).map(Duration::from_micros).collect();
        assert_eq!(percentile(&samples, 50), Duration::from_micros(10));
        assert_eq!(percentile(&samples, 95), Duration::from_micros(19));
        assert_eq!(percentile(&samples, 100), Duration::from_micros(20));
    }

    #[test]
    fn percentile_handles_a_single_measurement() {
        let samples = [Duration::from_nanos(42)];
        assert_eq!(percentile(&samples, 50), samples[0]);
        assert_eq!(percentile(&samples, 95), samples[0]);
    }
}
