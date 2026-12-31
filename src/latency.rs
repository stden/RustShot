//! Optional capture phase timing and percentile aggregation.

use std::time::{Duration, Instant};

/// The automatic work in a capture request, excluding interaction with the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Dispatch,
    Capture,
    Prepare,
    Clipboard,
}

impl Phase {
    pub const ALL: [Self; 4] = [
        Self::Dispatch,
        Self::Capture,
        Self::Prepare,
        Self::Clipboard,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Dispatch => "dispatch",
            Self::Capture => "capture",
            Self::Prepare => "conversion/crop",
            Self::Clipboard => "clipboard",
        }
    }
}

/// Per-request measurements. Total includes control overhead between phases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhaseTimings {
    pub dispatch: Duration,
    pub capture: Duration,
    pub prepare: Duration,
    pub clipboard: Duration,
    pub total: Duration,
}

impl PhaseTimings {
    pub fn duration(&self, phase: Phase) -> Duration {
        match phase {
            Phase::Dispatch => self.dispatch,
            Phase::Capture => self.capture,
            Phase::Prepare => self.prepare,
            Phase::Clipboard => self.clipboard,
        }
    }

    fn record(&mut self, phase: Phase, elapsed: Duration) {
        match phase {
            Phase::Dispatch => self.dispatch += elapsed,
            Phase::Capture => self.capture += elapsed,
            Phase::Prepare => self.prepare += elapsed,
            Phase::Clipboard => self.clipboard += elapsed,
        }
    }
}

/// Nearest-rank percentiles computed from successful requests only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Percentiles {
    pub count: usize,
    pub p50: Duration,
    pub p95: Duration,
    pub worst: Duration,
}

/// Summarize durations without modifying their input order.
pub fn summarize(samples: &[Duration]) -> Option<Percentiles> {
    summarize_in_place(&mut samples.to_vec())
}

// Two linear selections suffice. Only the upper partition can exceed p95.
fn summarize_in_place(samples: &mut [Duration]) -> Option<Percentiles> {
    let count = samples.len();
    let last = count.checked_sub(1)?;
    let (lower, pivot, upper) = samples.select_nth_unstable(last - count / 20);
    let p95 = *pivot;
    let p50 = if lower.is_empty() {
        p95
    } else {
        *lower.select_nth_unstable(last / 2).1
    };
    Some(Percentiles {
        count,
        p50,
        p95,
        worst: upper.iter().copied().max().unwrap_or(p95),
    })
}

/// Opt-in timing with no clock reads or allocation when disabled.
///
/// Pause after the background capture and resume before cropping when timing an
/// interactive selection. That keeps human selection time out of the total.
pub struct RequestTimer {
    started: Option<Instant>,
    paused: Option<Instant>,
    excluded: Duration,
    timings: PhaseTimings,
}

impl RequestTimer {
    pub fn new(enabled: bool) -> Self {
        Self::starting_at(enabled.then(Instant::now))
    }

    fn starting_at(started: Option<Instant>) -> Self {
        Self {
            started,
            paused: None,
            excluded: Duration::ZERO,
            timings: PhaseTimings::default(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.started.is_some()
    }

    /// Run the same operation and preserve its result, including its error text.
    pub fn measure<T>(
        &mut self,
        phase: Phase,
        operation: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        if !self.is_enabled() {
            return operation();
        }
        let started = Instant::now();
        let result = operation();
        self.timings.record(phase, started.elapsed());
        result
    }

    pub fn pause(&mut self) {
        self.pause_with(Instant::now);
    }

    /// Read the clock only when a pause actually starts.
    fn pause_with(&mut self, now: impl FnOnce() -> Instant) {
        if self.is_enabled() && self.paused.is_none() {
            self.paused = Some(now());
        }
    }

    pub fn resume(&mut self) {
        if self.paused.is_some() {
            self.resume_at(Instant::now());
        }
    }

    fn resume_at(&mut self, now: Instant) {
        if let Some(paused) = self.paused.take() {
            self.excluded += now.duration_since(paused);
        }
    }

    pub fn finish(self) -> Option<PhaseTimings> {
        if !self.is_enabled() {
            return None;
        }
        self.finish_at(Instant::now())
    }

    fn finish_at(mut self, now: Instant) -> Option<PhaseTimings> {
        let started = self.started?;
        self.resume_at(now);
        self.timings.total = now.duration_since(started).saturating_sub(self.excluded);
        Some(self.timings)
    }
}

fn clipboard_image(image: image::RgbaImage) -> arboard::ImageData<'static> {
    arboard::ImageData {
        width: image.width() as usize,
        height: image.height() as usize,
        bytes: std::borrow::Cow::Owned(image.into_raw()),
    }
}

/// Shared native clipboard operation for selection and the latency harness.
/// Linux clipboard-owner lifetime remains the caller's responsibility.
pub fn copy_image_to_clipboard(
    clipboard: &mut arboard::Clipboard,
    image: image::RgbaImage,
) -> Result<(), String> {
    clipboard
        .set_image(clipboard_image(image))
        .map_err(|e| format!("Failed to copy to clipboard: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    #[test]
    fn partitioned_percentiles_match_sorted_reference() {
        for n in 1..=512 {
            let mut data: Vec<_> = (0..n)
                .map(|i| Duration::from_nanos(((n - i) * 37 % 83) as u64))
                .collect();
            let mut sorted = data.clone();
            sorted.sort_unstable();
            let expected = Percentiles {
                count: n,
                p50: sorted[n.div_ceil(2) - 1],
                p95: sorted[(95 * n).div_ceil(100) - 1],
                worst: sorted[n - 1],
            };
            assert_eq!(summarize_in_place(&mut data), Some(expected));
        }
    }

    #[test]
    fn percentiles_use_nearest_rank_without_reordering_samples() {
        let samples: Vec<_> = (1..=20).rev().map(Duration::from_millis).collect();
        let original = samples.clone();
        let summary = summarize(&samples).unwrap();

        assert_eq!(summary.count, 20);
        assert_eq!(summary.p50, Duration::from_millis(10));
        assert_eq!(summary.p95, Duration::from_millis(19));
        assert_eq!(summary.worst, Duration::from_millis(20));
        assert_eq!(samples, original);
    }

    #[test]
    fn percentile_selection_matches_sorted_ranks_at_every_boundary() {
        let mut samples = Vec::new();
        for n in 1..=201 {
            samples.push(Duration::from_micros((n * 37 % 53) as u64));
            let mut sorted = samples.clone();
            sorted.sort_unstable();
            let actual = summarize(&samples).unwrap();
            assert_eq!(actual.count, n);
            assert_eq!(actual.p50, sorted[n.div_ceil(2) - 1]);
            assert_eq!(actual.p95, sorted[(95 * n).div_ceil(100) - 1]);
            assert_eq!(actual.worst, sorted[n - 1]);
        }
    }

    #[test]
    fn p95_rounds_up_the_rank_across_sample_counts() {
        for (count, rank) in [(19, 19), (20, 19), (21, 20), (39, 38), (40, 38)] {
            let samples: Vec<_> = (1..=count).rev().map(Duration::from_micros).collect();
            let summary = summarize(&samples).unwrap();
            assert_eq!(summary.p95, Duration::from_micros(rank), "n={count}");
            assert_eq!(summary.worst, Duration::from_micros(count));
        }
    }

    #[test]
    fn empty_and_single_sample_aggregations_are_defined() {
        assert_eq!(summarize(&[]), None);
        let summary = summarize(&[Duration::from_nanos(7)]).unwrap();
        assert_eq!(summary.count, 1);
        assert_eq!(summary.p50, Duration::from_nanos(7));
        assert_eq!(summary.p95, summary.p50);
        assert_eq!(summary.worst, summary.p50);
    }

    #[test]
    fn phase_measurements_accumulate_independently() {
        let mut sample = PhaseTimings::default();
        sample.record(Phase::Capture, Duration::from_millis(3));
        sample.record(Phase::Capture, Duration::from_millis(2));
        sample.record(Phase::Prepare, Duration::from_millis(1));

        assert_eq!(sample.duration(Phase::Capture), Duration::from_millis(5));
        assert_eq!(sample.duration(Phase::Prepare), Duration::from_millis(1));
        assert_eq!(sample.duration(Phase::Clipboard), Duration::ZERO);
    }

    #[test]
    fn phase_report_pairs_each_label_with_its_accumulated_time() {
        let mut sample = PhaseTimings::default();
        for (index, phase) in Phase::ALL.into_iter().enumerate() {
            sample.record(phase, Duration::from_millis(index as u64 + 1));
        }
        assert_eq!(
            Phase::ALL.map(|phase| (phase.name(), sample.duration(phase).as_millis())),
            [
                ("dispatch", 1),
                ("capture", 2),
                ("conversion/crop", 3),
                ("clipboard", 4),
            ]
        );
    }

    #[test]
    fn interactive_timer_tracks_pause_state_only_when_enabled() {
        for enabled in [false, true] {
            let mut timer = RequestTimer::new(enabled);
            timer.pause();
            let paused = timer.paused;
            assert_eq!(paused.is_some(), enabled);
            timer.pause();
            assert_eq!(timer.paused, paused);
            timer.resume();
            assert!(timer.paused.is_none());
            let excluded = timer.excluded;
            timer.resume();
            assert_eq!(timer.excluded, excluded);
            assert_eq!(timer.finish().is_some(), enabled);
        }
    }

    #[test]
    fn disabled_timing_preserves_operation_order_and_values() {
        let operations = RefCell::new(Vec::new());
        let mut timer = RequestTimer::new(false);
        let value = timer
            .measure(Phase::Capture, || {
                operations.borrow_mut().push("capture");
                Ok(42)
            })
            .unwrap();
        timer
            .measure(Phase::Clipboard, || {
                operations.borrow_mut().push("clipboard");
                Ok(())
            })
            .unwrap();

        assert_eq!(value, 42);
        assert_eq!(*operations.borrow(), ["capture", "clipboard"]);
        assert!(!timer.is_enabled());
        assert_eq!(timer.finish(), None);
    }

    #[test]
    fn enabled_timing_records_only_the_measured_phase() {
        let mut timer = RequestTimer::new(true);
        timer
            .measure(Phase::Capture, || {
                std::thread::sleep(Duration::from_millis(2));
                Ok(())
            })
            .unwrap();
        let sample = timer.finish().unwrap();

        assert!(sample.duration(Phase::Capture) >= Duration::from_millis(2));
        assert_eq!(sample.duration(Phase::Clipboard), Duration::ZERO);
    }

    #[test]
    fn timing_preserves_the_original_operation_error() {
        for enabled in [false, true] {
            let mut timer = RequestTimer::new(enabled);
            let result: Result<(), String> =
                timer.measure(Phase::Capture, || Err("capture denied".to_string()));
            assert_eq!(result, Err("capture denied".to_string()));
        }
    }

    #[test]
    fn disabled_timer_never_consults_the_clock_to_pause() {
        let start = Instant::now();
        let reads = std::cell::Cell::new(0);
        let clock = || {
            reads.set(reads.get() + 1);
            start
        };
        let mut disabled = RequestTimer::new(false);
        disabled.pause_with(clock);
        assert_eq!(disabled.finish_at(start), None);
        assert_eq!(reads.get(), 0);

        let mut enabled = RequestTimer::starting_at(Some(start));
        enabled.pause_with(clock);
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn total_excludes_paused_human_selection_time() {
        let start = Instant::now();
        let mut timer = RequestTimer::starting_at(Some(start));
        let mut timestamps = [4, 5].into_iter();
        let mut clock = || start + Duration::from_millis(timestamps.next().unwrap());
        timer.pause_with(&mut clock);
        timer.pause_with(clock);
        assert_eq!(
            timestamps.next(),
            Some(5),
            "a second pause must not read the clock"
        );
        timer.resume_at(start + Duration::from_millis(104));
        timer.resume_at(start + Duration::from_millis(105));
        let sample = timer.finish_at(start + Duration::from_millis(110)).unwrap();

        assert_eq!(sample.total, Duration::from_millis(10));
    }

    #[test]
    fn finishing_while_paused_excludes_the_remaining_wait() {
        let start = Instant::now();
        let mut timer = RequestTimer::starting_at(Some(start));
        timer.pause_with(|| start + Duration::from_millis(3));

        assert_eq!(
            timer
                .finish_at(start + Duration::from_secs(2))
                .unwrap()
                .total,
            Duration::from_millis(3)
        );
    }

    #[test]
    fn clipboard_image_preserves_dimensions_and_owned_pixels() {
        let pixels = vec![1, 2, 3, 255, 4, 5, 6, 128];
        let image = image::RgbaImage::from_raw(2, 1, pixels.clone()).unwrap();

        let data = clipboard_image(image);

        assert_eq!((data.width, data.height), (2, 1));
        assert_eq!(data.bytes.as_ref(), pixels);
        assert!(matches!(data.bytes, std::borrow::Cow::Owned(_)));
    }
}
