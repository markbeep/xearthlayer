//! Per-sample figures of the tile parts: what answered each read, what the
//! parts cost to build, and what fell back to the whole tile.
//!
//! [`start_sample_log`] closes the window every
//! `metrics::MEMORY_SAMPLE_INTERVAL` (the memory sample's cadence) and logs
//! one `Tile parts sample` line. The numbers go to the log only.

use std::sync::{Mutex, Weak};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::TilePart;
use crate::metrics::{LatencySummary, LatencyWindow, MEMORY_SAMPLE_INTERVAL};

/// What answered a read of a tile's file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadAnswer {
    /// The header alone.
    Header,
    /// The head part.
    Head,
    /// A levels part.
    Levels,
    /// The whole tile.
    Whole,
}

/// Why a read a part covers was answered by the whole tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// The part could not be built.
    Build,
    /// The part was not ready in time.
    Deadline,
}

/// One closed sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartSample {
    pub reads_header: u64,
    pub reads_head: u64,
    pub reads_levels: u64,
    pub reads_whole: u64,
    /// Build times of the head parts.
    pub head: Option<LatencySummary>,
    /// Build times of the levels parts.
    pub levels: Option<LatencySummary>,
    /// Chunks downloaded for the parts built.
    pub downloads: u64,
    pub fallback_build: u64,
    pub fallback_deadline: u64,
    /// First reads from the start of a file that reach past the head part.
    pub oversized_first_reads: u64,
}

/// The sample being filled.
#[derive(Default)]
struct Window {
    /// The counters; its summaries stay `None` until the window closes.
    counts: PartSample,
    head: LatencyWindow,
    levels: LatencyWindow,
}

/// The counters and build times of the tile parts since the last sample.
#[derive(Default)]
pub struct PartStats {
    window: Mutex<Window>,
}

impl PartStats {
    /// Records one read and what answered it.
    pub fn read(&self, answer: ReadAnswer) {
        self.record(|w| match answer {
            ReadAnswer::Header => w.counts.reads_header += 1,
            ReadAnswer::Head => w.counts.reads_head += 1,
            ReadAnswer::Levels => w.counts.reads_levels += 1,
            ReadAnswer::Whole => w.counts.reads_whole += 1,
        });
    }

    /// Records one part built in `elapsed` from `downloads` downloaded
    /// chunks.
    pub fn built(&self, part: TilePart, elapsed: Duration, downloads: u32) {
        let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.record(|w| {
            w.counts.downloads += u64::from(downloads);
            match part {
                TilePart::Head => w.head.record(us),
                TilePart::Levels(_) => w.levels.record(us),
            }
        });
    }

    /// Records one read that fell back to the whole tile.
    pub fn fallback(&self, reason: Fallback) {
        self.record(|w| match reason {
            Fallback::Build => w.counts.fallback_build += 1,
            Fallback::Deadline => w.counts.fallback_deadline += 1,
        });
    }

    /// Records one first read from the start of a file that reaches past the
    /// head part.
    pub fn oversized_first_read(&self) {
        self.record(|w| w.counts.oversized_first_reads += 1);
    }

    fn record(&self, f: impl FnOnce(&mut Window)) {
        if let Ok(mut w) = self.window.lock() {
            f(&mut w);
        }
    }

    /// Closes the window. `None` when nothing happened in it.
    pub fn take_sample(&self) -> Option<PartSample> {
        let mut w = std::mem::take(&mut *self.window.lock().ok()?);
        let sample = PartSample {
            head: w.head.take(),
            levels: w.levels.take(),
            ..w.counts
        };
        (sample != PartSample::default()).then_some(sample)
    }

    /// Logs the sample as `Tile parts sample`, unless it was idle.
    fn log_sample(&self) {
        let Some(s) = self.take_sample() else {
            return;
        };
        // Milliseconds to two decimals, zero when nothing was built.
        let ms = |us: u64| (us as f64 / 10.0).round() / 100.0;
        let fig = |s: Option<LatencySummary>| {
            s.map_or((0, 0.0, 0.0), |s| (s.count, ms(s.median_us), ms(s.p95_us)))
        };
        let (built_head, head_p50_ms, head_p95_ms) = fig(s.head);
        let (built_levels, levels_p50_ms, levels_p95_ms) = fig(s.levels);
        tracing::info!(
            reads_header = s.reads_header,
            reads_head = s.reads_head,
            reads_levels = s.reads_levels,
            reads_whole = s.reads_whole,
            built_head,
            head_p50_ms,
            head_p95_ms,
            built_levels,
            levels_p50_ms,
            levels_p95_ms,
            downloads = s.downloads,
            fallback_build = s.fallback_build,
            fallback_deadline = s.fallback_deadline,
            oversized_first_reads = s.oversized_first_reads,
            "Tile parts sample"
        );
    }
}

/// Logs a sample of `stats` every [`MEMORY_SAMPLE_INTERVAL`], idle windows
/// skipped, until `shutdown` is cancelled or the stats are dropped. Must be
/// called inside a Tokio runtime.
pub fn start_sample_log(stats: Weak<PartStats>, shutdown: CancellationToken) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(MEMORY_SAMPLE_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            let Some(stats) = stats.upgrade() else {
                break;
            };
            stats.log_sample();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn an_idle_window_has_no_sample() {
        assert_eq!(PartStats::default().take_sample(), None);
    }

    #[test]
    fn a_sample_counts_its_window_and_starts_a_new_one() {
        let stats = PartStats::default();
        stats.read(ReadAnswer::Head);
        stats.read(ReadAnswer::Levels);
        stats.read(ReadAnswer::Levels);
        stats.read(ReadAnswer::Whole);
        stats.built(TilePart::Head, Duration::from_millis(54), 16);
        stats.built(TilePart::Levels(3), Duration::from_millis(64), 4);
        stats.fallback(Fallback::Build);
        stats.oversized_first_read();
        let s = stats.take_sample().unwrap();
        assert_eq!(
            (s.reads_header, s.reads_head, s.reads_levels, s.reads_whole),
            (0, 1, 2, 1)
        );
        assert_eq!(s.head.unwrap().median_us, 54_000);
        assert_eq!(s.levels.unwrap().count, 1);
        assert_eq!(
            (
                s.downloads,
                s.fallback_build,
                s.fallback_deadline,
                s.oversized_first_reads
            ),
            (20, 1, 0, 1)
        );
        assert_eq!(stats.take_sample(), None);
    }

    /// The log task closes a window each period, and none after shutdown.
    #[tokio::test(start_paused = true)]
    async fn the_sample_log_closes_windows_until_shutdown() {
        let stats = Arc::new(PartStats::default());
        let shutdown = CancellationToken::new();
        start_sample_log(Arc::downgrade(&stats), shutdown.clone());
        let past_a_period = MEMORY_SAMPLE_INTERVAL + Duration::from_secs(1);

        stats.read(ReadAnswer::Header);
        tokio::time::sleep(past_a_period).await;
        assert_eq!(stats.take_sample(), None);

        shutdown.cancel();
        stats.read(ReadAnswer::Header);
        tokio::time::sleep(past_a_period).await;
        assert_eq!(stats.take_sample().unwrap().reads_header, 1);
    }
}
