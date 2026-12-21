// SPDX-License-Identifier: GPL-3.0-or-later
//! What a command started from a file-manager menu has done so far. The
//! command loops write it; the progress window (`gui::quick_run`) reads it.
//! Every function does nothing unless [`track`] ran, as in a terminal.
#![cfg_attr(
    not(feature = "gui"),
    allow(dead_code, reason = "only the progress window of a GUI build reads the run")
)]

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bigimage_core::ConvertOutcome;

/// Counts and timing of the running command.
#[derive(Debug, Clone, Default)]
pub(crate) struct Run {
    /// Subcommand name (`convert`, `resize`…); empty until [`begin`].
    pub(crate) operation: &'static str,
    pub(crate) total: usize,
    pub(crate) written: usize,
    pub(crate) skipped: usize,
    pub(crate) failed: usize,
    /// The first failure, already translated and printable.
    pub(crate) first_error: Option<String>,
    /// Sizes of the written files and of their inputs.
    pub(crate) bytes_in: u64,
    pub(crate) bytes_out: u64,
    /// File name of the input being processed.
    pub(crate) file: String,
    /// When the first file started, and when the last one finished.
    started: Option<Instant>,
    last_finish: Option<Instant>,
}

static RUN: Mutex<Option<Run>> = Mutex::new(None);

fn run() -> MutexGuard<'static, Option<Run>> {
    RUN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Start recording; before the command runs.
pub(crate) fn track() {
    *run() = Some(Run::default());
}

/// The run so far; `None` when nothing is recorded.
pub(crate) fn snapshot() -> Option<Run> {
    run().clone()
}

/// `operation` is about to process `total` files.
pub(crate) fn begin(operation: &'static str, total: usize) {
    if let Some(run) = run().as_mut() {
        *run = Run { operation, total, started: Some(Instant::now()), ..Run::default() };
    }
}

/// `input` is the file being processed from now on.
pub(crate) fn file(input: &Path) {
    if let Some(run) = run().as_mut() {
        let name = input.file_name().map_or(input, Path::new);
        run.file = crate::codec::printable_text(&name.to_string_lossy());
    }
}

/// `input` finished without an error.
pub(crate) fn finished(input: &Path, outcome: &ConvertOutcome) {
    if let Some(run) = run().as_mut() {
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
        match outcome {
            ConvertOutcome::Written { output } => {
                run.written += 1;
                run.bytes_in += size(input);
                run.bytes_out += size(output);
            }
            ConvertOutcome::Skipped { .. } | ConvertOutcome::Unchanged { .. } => run.skipped += 1,
        }
        run.last_finish = Some(Instant::now());
    }
}

/// A file failed; `message` is the sentence the report prints.
pub(crate) fn failed(message: &str) {
    if let Some(run) = run().as_mut() {
        run.failed += 1;
        run.first_error.get_or_insert_with(|| crate::codec::printable_text(message));
        run.last_finish = Some(Instant::now());
    }
}

/// The command failed as a whole. Whether a run was recorded: if so, its
/// window shows the message (unless a file already explained the failure).
pub(crate) fn aborted(message: &str) -> bool {
    match run().as_mut() {
        Some(run) => {
            run.first_error.get_or_insert_with(|| message.to_owned());
            true
        }
        None => false,
    }
}

impl Run {
    pub(crate) fn done(&self) -> usize {
        self.written + self.skipped + self.failed
    }

    /// Time since the first file started.
    pub(crate) fn elapsed(&self, now: Instant) -> Duration {
        self.started.map_or(Duration::ZERO, |started| now.saturating_duration_since(started))
    }

    /// Time the finished files took, from the first start to the last end.
    pub(crate) fn duration(&self) -> Duration {
        self.last_finish.map_or(Duration::ZERO, |last| self.elapsed(last))
    }

    /// Completed share, `0.0..=1.0`, and the time left, from the average of
    /// the finished files. The current file counts for the time it has taken
    /// against that average, up to 95 %. No estimate before the first one ends.
    pub(crate) fn estimate(&self, now: Instant) -> (f64, Option<Duration>) {
        let done = self.done();
        let (Some(started), Some(last)) = (self.started, self.last_finish) else {
            return (0.0, None);
        };
        if done == 0 || done >= self.total {
            return (if done == 0 { 0.0 } else { 1.0 }, None);
        }
        let average = last.saturating_duration_since(started).as_secs_f64() / done as f64;
        let current = now.saturating_duration_since(last).as_secs_f64();
        let share = if average > 0.0 { (current / average).min(0.95) } else { 0.0 };
        let left = (self.total - done) as f64 - share;
        let fraction = 1.0 - left / self.total as f64;
        (fraction, Some(Duration::from_secs_f64((left * average).max(0.0))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_follows_the_average_of_finished_files() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut run = Run { total: 10, started: Some(start), ..Run::default() };
        assert_eq!(run.estimate(at(3)), (0.0, None), "nothing finished yet");
        assert_eq!(run.elapsed(at(3)), Duration::from_secs(3));

        // Two files in 8 s: 4 s each, 8 files to go.
        run.written = 1;
        run.failed = 1;
        run.last_finish = Some(at(8));
        let (fraction, left) = run.estimate(at(8));
        assert!((fraction - 0.2).abs() < 1e-9, "{fraction}");
        assert_eq!(left, Some(Duration::from_secs(32)));
        // Half-way through the third.
        let (fraction, left) = run.estimate(at(10));
        assert!((fraction - 0.25).abs() < 1e-9, "{fraction}");
        assert_eq!(left, Some(Duration::from_secs(30)));
        // A slow file never counts as finished.
        assert!(run.estimate(at(100)).0 < 0.3);

        run.written = 9;
        assert_eq!(run.estimate(at(100)), (1.0, None));
    }
}
