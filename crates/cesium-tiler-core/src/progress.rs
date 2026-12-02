//! Single-line TTY progress reporting with accurate ETA (including after `--resume`)
//! and automatic fallback to standard `log::info!` lines when stderr is redirected.

use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

/// Format a duration in seconds into a compact human-readable string (`42s`, `14m 08s`, `03h 14m 22s`).
pub fn format_duration_hms(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--".to_string();
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m:02}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Compute remaining seconds from the items completed **in this run** (`done - start_offset`),
/// ensuring accurate ETA even immediately after a `--resume`.
pub fn estimate_eta_secs(
    done: u64,
    total: u64,
    start_offset: u64,
    elapsed_secs: f64,
) -> Option<f64> {
    if done >= total {
        return Some(0.0);
    }
    let processed_this_run = done.saturating_sub(start_offset);
    if processed_this_run == 0 || elapsed_secs <= 1e-3 {
        return None;
    }
    let remaining = total - done;
    let rate = processed_this_run as f64 / elapsed_secs;
    if rate <= 0.0 {
        None
    } else {
        Some(remaining as f64 / rate)
    }
}

/// Single-line in-place terminal progress reporter.
///
/// - When `stderr` is an interactive TTY: rewrites the same line using `\r\x1b[2K` and
///   emits a trailing newline cleanly on `finish()` (or `Drop`).
/// - When `stderr` is redirected (file/pipe/CI): emits standard `log::info!` lines without ANSI codes.
pub struct ProgressReporter {
    is_tty: bool,
    started_at: Instant,
    last_draw: Option<Instant>,
    min_interval: Duration,
    wrote_tty_line: bool,
}

impl ProgressReporter {
    /// Create a new progress reporter anchored at `started_at`, auto-detecting TTY stderr.
    pub fn new(started_at: Instant) -> Self {
        Self {
            is_tty: io::stderr().is_terminal(),
            started_at,
            last_draw: None,
            min_interval: Duration::from_millis(200),
            wrote_tty_line: false,
        }
    }

    /// Update the progress display. Always renders when `force == true` (e.g. at 100%).
    pub fn update(&mut self, msg: &str, force: bool) {
        let now = Instant::now();
        if !force {
            if let Some(prev) = self.last_draw {
                if now.duration_since(prev) < self.min_interval {
                    return;
                }
            }
        }
        self.last_draw = Some(now);

        if self.is_tty {
            let mut err = io::stderr().lock();
            let _ = write!(err, "\r\x1b[2K{msg}");
            let _ = err.flush();
            self.wrote_tty_line = true;
        } else {
            log::info!("{msg}");
        }
    }

    /// Elapsed seconds since `started_at`.
    pub fn elapsed_secs(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64().max(1e-3)
    }

    /// Terminate the in-place TTY line with a newline so subsequent output starts cleanly.
    pub fn finish(&mut self) {
        if self.is_tty && self.wrote_tty_line {
            let mut err = io::stderr().lock();
            let _ = writeln!(err);
            let _ = err.flush();
            self.wrote_tty_line = false;
        }
    }
}

impl Drop for ProgressReporter {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_duration_and_eta_handle_resume_correctly() {
        assert_eq!(format_duration_hms(42.0), "42s");
        assert_eq!(format_duration_hms(125.0), "02m 05s");
        assert_eq!(format_duration_hms(3725.0), "01h 02m 05s");

        // Resumed at 500/1000, processed 100 more in 10s -> 10 items/s -> 400 left = 40s ETA!
        let eta = estimate_eta_secs(600, 1000, 500, 10.0).unwrap();
        assert!((eta - 40.0).abs() < 1e-6);
        assert_eq!(estimate_eta_secs(1000, 1000, 500, 10.0), Some(0.0));
        assert_eq!(estimate_eta_secs(500, 1000, 500, 10.0), None);
    }
}
