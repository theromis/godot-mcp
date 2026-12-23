//! Tells from outside whether the main loop of a running script is idle.
//!
//! Silence does not: a loop with nothing left to do is as quiet as one that works for seconds
//! inside a single frame. Nor does the CPU load: with `--fixed-fps` the idle loop keeps a core
//! busy too, and a frame that waits for another process uses none. Godot's own frame reports do.
//! With `--print-fps` the main loop prints `Project FPS: 145 (6.89 mspf)` about once a second,
//! always between two frames, so the reports keep coming while frames go by and stop during a
//! long one. The first three are left out by Godot, so they start about 4 seconds after the loop.

use std::ops::RangeInclusive;
use std::time::Duration;
use tokio::time::Instant;

/// The engine option that turns the reports on.
pub(crate) const REPORT_FRAMES: &str = "--print-fps";

const REPORT_START: &[u8] = b"Project FPS: ";
/// The other line the option brings, printed once while Godot starts.
const VSYNC_START: &[u8] = b"Requested V-Sync mode: ";
/// More than any of these lines has: a report about 30 bytes, the one on V-Sync up to 88.
const LINE_MAX: usize = 128;

/// The least silence that counts as idle.
const IDLE_SILENCE: Duration = Duration::from_millis(1500);
/// How far apart two reports arrive when only short frames went by between them. A later one had
/// to wait for a long frame. One that comes at once says nothing about the time between: Godot
/// was late with the one before, or its output was held back.
const REPORT_GAP: RangeInclusive<Duration> =
    Duration::from_millis(500)..=Duration::from_millis(1500);
/// With fewer frames between two reports, each of them did some work: an idle loop makes about
/// 145 a second, and many thousands with `--fixed-fps`.
const IDLE_FRAMES: u64 = 10;

/// One report: when it arrived, and the frames since the one before it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameReport {
    pub(crate) at: Instant,
    pub(crate) frames: u64,
}

/// Takes what [`REPORT_FRAMES`] makes Godot print out of a script's stdout, which then reads as
/// it would without the option.
#[derive(Debug, Default)]
pub(crate) struct ReportFilter {
    /// The line on V-Sync is past, so another one like it is the script's own.
    started: bool,
    /// The end of what was read, as long as it may be the first part of such a line.
    held: Vec<u8>,
}

enum Reading {
    /// A line of the engine, with the frames if it is a report.
    Engine {
        len: usize,
        frames: Option<u64>,
    },
    /// Everything so far fits such a line, and its end is missing.
    Unfinished,
    Own,
}

impl ReportFilter {
    /// Splits what was read into the script's own output and the frames of each report.
    pub(crate) fn split(&mut self, read: &[u8]) -> (Vec<u8>, Vec<u64>) {
        let mut bytes = std::mem::take(&mut self.held);
        bytes.extend_from_slice(read);
        let mut own = Vec::with_capacity(bytes.len());
        let mut reports = Vec::new();
        let mut rest = bytes.as_slice();
        // A report also follows a line the script left open, so it can start anywhere.
        while let Some(start) = rest
            .iter()
            .position(|byte| [REPORT_START[0], VSYNC_START[0]].contains(byte))
        {
            own.extend_from_slice(&rest[..start]);
            rest = &rest[start..];
            match self.read(rest) {
                Reading::Engine { len, frames } => {
                    self.started |= frames.is_none();
                    reports.extend(frames);
                    rest = &rest[len..];
                }
                Reading::Unfinished => {
                    self.held = rest.to_vec();
                    rest = &[];
                }
                Reading::Own => {
                    own.push(rest[0]);
                    rest = &rest[1..];
                }
            }
        }
        own.extend_from_slice(rest);
        (own, reports)
    }

    /// What was held back when the stream ended: the script's own output after all.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }

    fn read(&self, bytes: &[u8]) -> Reading {
        let starts: &[&[u8]] = if self.started {
            &[REPORT_START]
        } else {
            &[REPORT_START, VSYNC_START]
        };
        let Some(start) = starts.iter().find(|start| bytes.starts_with(start)) else {
            return if starts.iter().any(|start| start.starts_with(bytes)) {
                Reading::Unfinished
            } else {
                Reading::Own
            };
        };
        let Some(end) = bytes.iter().take(LINE_MAX).position(|byte| *byte == b'\n') else {
            return if bytes.len() < LINE_MAX {
                Reading::Unfinished
            } else {
                Reading::Own
            };
        };
        let frames = reported_frames(&bytes[start.len()..end]);
        if *start == REPORT_START && frames.is_none() {
            return Reading::Own;
        }
        Reading::Engine {
            len: end + 1,
            frames,
        }
    }
}

/// The frames in `145 (6.89 mspf)`, which Windows ends with a carriage return.
fn reported_frames(report: &[u8]) -> Option<u64> {
    let report = std::str::from_utf8(report).ok()?;
    let report = report.strip_suffix('\r').unwrap_or(report);
    let (frames, duration) = report.strip_suffix(" mspf)")?.split_once(" (")?;
    duration.parse::<f64>().ok()?;
    frames.parse().ok()
}

/// Follows a script's output and frame reports until they show an idle main loop.
#[derive(Debug)]
pub(crate) struct IdleWatch {
    bytes: u64,
    /// Since when the script has printed nothing.
    silent_since: Instant,
    /// The last report of this silence.
    last_report: Option<Instant>,
}

impl IdleWatch {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            bytes: 0,
            silent_since: now,
            last_report: None,
        }
    }

    /// Whether the newest of `reports`, the ones since the last call, shows an idle loop: the
    /// script (which printed `bytes` in all) has been silent for long enough, and since the
    /// report before only short frames went by. No report means no answer: a long frame is work.
    pub(crate) fn is_idle(&mut self, now: Instant, bytes: u64, reports: &[FrameReport]) -> bool {
        if bytes != self.bytes {
            *self = Self {
                bytes,
                ..Self::new(now)
            };
            return false;
        }
        let mut idle = false;
        for report in reports {
            let short_frames = report.frames >= IDLE_FRAMES
                && self
                    .last_report
                    .is_some_and(|last| REPORT_GAP.contains(&report.at.duration_since(last)));
            idle = short_frames && report.at.duration_since(self.silent_since) >= IDLE_SILENCE;
            self.last_report = Some(report.at);
        }
        idle
    }
}

#[cfg(test)]
mod tests {
    use super::{FrameReport, IdleWatch, ReportFilter};
    use std::time::Duration;
    use tokio::time::Instant;

    /// Everything the filter lets through of `reads`, and the reports it took out.
    fn filtered(reads: &[&[u8]]) -> (String, Vec<u64>) {
        let mut filter = ReportFilter::default();
        let (mut own, mut reports) = (Vec::new(), Vec::new());
        for read in reads {
            let (text, frames) = filter.split(read);
            own.extend(text);
            reports.extend(frames);
        }
        own.extend(filter.finish());
        (String::from_utf8(own).expect("text"), reports)
    }

    #[test]
    fn frame_reports_are_taken_out_wherever_they_stand() {
        let output = b"one\nProject FPS: 145 (6.89 mspf)\ntwo\nProject FPS: 777056 (0.00 mspf)\r\nhalf Project FPS: 1 (1000.00 mspf)\n a line\n";
        let expected = (
            "one\ntwo\nhalf  a line\n".to_string(),
            vec![145, 777_056, 1],
        );
        assert_eq!(filtered(&[output]), expected);
        // However the reads cut the stream.
        for at in 0..=output.len() {
            let (start, end) = output.split_at(at);
            assert_eq!(filtered(&[start, end]), expected, "cut at {at}");
        }
        let bytes: Vec<&[u8]> = output.chunks(1).collect();
        assert_eq!(filtered(&bytes), expected);
    }

    #[test]
    fn the_line_on_vsync_is_taken_out_once() {
        for mode in [
            "Disabled",
            "Enabled - FPS will likely be capped to the monitor refresh rate.",
        ] {
            let line = format!("Requested V-Sync mode: {mode}\n");
            let output = format!("Godot Engine\n{line}\nReady\n{line}");
            let expected = (format!("Godot Engine\n\nReady\n{line}"), Vec::new());
            for at in 0..=output.len() {
                let (start, end) = output.as_bytes().split_at(at);
                assert_eq!(filtered(&[start, end]), expected, "cut at {at}");
            }
        }
    }

    #[test]
    fn output_that_only_resembles_a_frame_report_is_kept() {
        for own in [
            "Project FPS: 60\n",
            "Project FPS: many (6.89 mspf)\n",
            "Project FPS: 145 (fast mspf)\n",
            "Editor FPS: 145 (6.89 mspf)\n",
            "Project FPS: 145 (6.89 mspf) in the pond\n",
            "PProject FPS",
            "Project FPS: 145 (6.89 mspf)",
            "P",
        ] {
            assert_eq!(filtered(&[own.as_bytes()]), (own.to_string(), Vec::new()));
        }
        // A long line that starts like a report is not held back.
        let long = format!("Project FPS: {}", "1".repeat(150));
        let (text, reports) = ReportFilter::default().split(long.as_bytes());
        assert_eq!(
            (String::from_utf8(text).expect("text"), reports),
            (long, vec![])
        );
    }

    /// Feeds the watch one report per entry, `(seconds, frames)`, after output at second 0, and
    /// returns the second that showed an idle loop.
    fn idle_at(reports: &[(f64, u64)]) -> Option<f64> {
        let start = Instant::now();
        let mut watch = IdleWatch::new(start);
        assert!(!watch.is_idle(start, 10, &[]));
        reports.iter().find_map(|&(second, frames)| {
            let at = start + Duration::from_secs_f64(second);
            watch
                .is_idle(at, 10, &[FrameReport { at, frames }])
                .then_some(second)
        })
    }

    #[test]
    fn short_frames_without_output_are_idle() {
        assert_eq!(idle_at(&[(4.0, 145), (5.0, 145)]), Some(5.0));
        assert_eq!(
            idle_at(&[(0.4, 700_000), (1.4, 700_000), (2.4, 700_000)]),
            Some(2.4)
        );
        // The long frame is over, and nothing followed it.
        assert_eq!(idle_at(&[(6.0, 3), (6.2, 28), (7.2, 145)]), Some(7.2));
    }

    #[test]
    fn a_long_frame_is_not_idle() {
        // No report during the frame, one after it that counts the frames before it.
        assert_eq!(idle_at(&[(1.0, 145), (7.0, 145)]), None);
        // A long frame can end just before a report is due, which then follows at once.
        assert_eq!(idle_at(&[(6.9, 145), (7.0, 14)]), None);
        // Frame after frame of work.
        assert_eq!(idle_at(&[(1.2, 3), (2.1, 2), (3.4, 4), (4.3, 2)]), None);
    }

    #[test]
    fn reports_that_arrive_together_are_not_idle() {
        let start = Instant::now();
        let at = start + Duration::from_secs(60);
        let together = [FrameReport { at, frames: 145 }; 20];
        assert!(!IdleWatch::new(start).is_idle(at, 0, &together));
    }

    #[test]
    fn output_between_the_reports_starts_the_silence_anew() {
        let start = Instant::now();
        let second = |second: u64| start + Duration::from_secs(second);
        let report = |at: Instant| [FrameReport { at, frames: 145 }];
        let mut watch = IdleWatch::new(start);
        assert!(!watch.is_idle(second(4), 0, &report(second(4))));
        // Output that came with the report, or shortly before it.
        assert!(!watch.is_idle(second(5), 20, &report(second(5))));
        assert!(!watch.is_idle(second(6), 20, &report(second(6))));
        assert!(watch.is_idle(second(7), 20, &report(second(7))));
    }
}
