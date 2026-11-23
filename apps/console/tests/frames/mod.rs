//! The window's frame log (`console_ui::profile`, feature `profile`; spec §1.5 M-06, M3 plan
//! decision 12), as the desktop drivers read it: one line per frame with its CPU time in the
//! window's thread (`render`, `layout`, `prepaint`, `paint`, and their `span`), the rows it
//! shaped, and what the thread did for the panes since the frame before (`events`).
//!
//! The drivers start the window with `CONSOLE_FRAME_LOG` naming a file, note the wall-clock
//! time around each part of a scenario, and summarise the frames inside it.

use std::fmt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The environment variable the window's frame timer writes to (`console_ui::profile::LOG_VAR`).
pub(crate) const LOG_VAR: &str = "CONSOLE_FRAME_LOG";

/// One frame, as the log has it (times in µs).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Frame {
    /// The frame's start, ms since the Unix epoch.
    pub(crate) at: u128,
    pub(crate) span: u64,
    pub(crate) render: u64,
    pub(crate) layout: u64,
    pub(crate) prepaint: u64,
    pub(crate) paint: u64,
    pub(crate) panes: u32,
    pub(crate) rows: u64,
    pub(crate) events: u64,
    pub(crate) event_us: u64,
}

/// The wall-clock time now, ms since the Unix epoch (the log's clock).
pub(crate) fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis())
}

/// Every frame of the log at `path` (none when it is missing).
pub(crate) fn read(path: &Path) -> Vec<Frame> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            if fields.next()? != "f" {
                return None;
            }
            let mut next = || fields.next().and_then(|field| field.parse::<u128>().ok());
            Some(Frame {
                at: next()?,
                span: next()? as u64,
                render: next()? as u64,
                layout: next()? as u64,
                prepaint: next()? as u64,
                paint: next()? as u64,
                panes: next()? as u32,
                rows: next()? as u64,
                events: next()? as u64,
                event_us: next()? as u64,
            })
        })
        .collect()
}

/// What the frames of a stretch of time were.
#[derive(Debug, Clone, Default)]
pub(crate) struct Stats {
    pub(crate) frames: usize,
    pub(crate) seconds: f64,
    /// Frame `span`, ms.
    pub(crate) p50: f64,
    pub(crate) p95: f64,
    pub(crate) max: f64,
    pub(crate) over_one_frame: usize,
    pub(crate) over_50ms: usize,
    /// The phases' p95, ms.
    pub(crate) render: f64,
    pub(crate) layout: f64,
    pub(crate) prepaint: f64,
    pub(crate) paint: f64,
    pub(crate) rows_mean: f64,
    pub(crate) rows_max: u64,
    pub(crate) events_per_s: f64,
    /// ms per second the window's thread spent applying what the daemon said.
    pub(crate) event_ms_per_s: f64,
}

impl Stats {
    /// Spec §1.5 M-06 on the frame's CPU time: p95 ≤ 16.7 ms and no frame over 50 ms.
    pub(crate) fn meets_m06(&self) -> bool {
        self.frames > 0 && self.p95 <= 16.7 && self.max <= 50.0
    }
}

fn percentile(values: &mut [u64], share: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_unstable();
    let at =
        ((share * values.len() as f64).ceil() as usize).saturating_sub(1).min(values.len() - 1);
    values[at] as f64 / 1e3
}

/// The frames that started within `from..to` (ms since the Unix epoch).
pub(crate) fn stats(frames: &[Frame], from: u128, to: u128) -> Stats {
    let inside: Vec<&Frame> = frames.iter().filter(|f| f.at >= from && f.at < to).collect();
    let seconds = (to.saturating_sub(from)) as f64 / 1e3;
    let column = |pick: fn(&Frame) -> u64| inside.iter().map(|f| pick(f)).collect::<Vec<u64>>();
    let mut spans = column(|f| f.span);
    let max = spans.iter().copied().max().unwrap_or(0) as f64 / 1e3;
    let over_one_frame = spans.iter().filter(|span| **span > 16_700).count();
    let over_50ms = spans.iter().filter(|span| **span > 50_000).count();
    let rows: u64 = inside.iter().map(|f| f.rows).sum();
    let events: u64 = inside.iter().map(|f| f.events).sum();
    let event_us: u64 = inside.iter().map(|f| f.event_us).sum();
    Stats {
        frames: inside.len(),
        seconds,
        p50: percentile(&mut spans, 0.5),
        p95: percentile(&mut spans, 0.95),
        max,
        over_one_frame,
        over_50ms,
        render: percentile(&mut column(|f| f.render), 0.95),
        layout: percentile(&mut column(|f| f.layout), 0.95),
        prepaint: percentile(&mut column(|f| f.prepaint), 0.95),
        paint: percentile(&mut column(|f| f.paint), 0.95),
        rows_mean: rows as f64 / inside.len().max(1) as f64,
        rows_max: inside.iter().map(|f| f.rows).max().unwrap_or(0),
        events_per_s: events as f64 / seconds.max(1e-3),
        event_ms_per_s: event_us as f64 / 1e3 / seconds.max(1e-3),
    }
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} frames in {:.1} s ({:.1}/s); CPU frame time p50 {:.2} ms, p95 {:.2} ms, max {:.2} \
             ms, {} over 16.7 ms, {} over 50 ms; p95 render {:.2}, layout {:.2}, prepaint {:.2}, \
             paint {:.2} ms; rows shaped {:.1} a frame (max {}); {:.0} daemon events/s taking \
             {:.1} ms/s",
            self.frames,
            self.seconds,
            self.frames as f64 / self.seconds.max(1e-3),
            self.p50,
            self.p95,
            self.max,
            self.over_one_frame,
            self.over_50ms,
            self.render,
            self.layout,
            self.prepaint,
            self.paint,
            self.rows_mean,
            self.rows_max,
            self.events_per_s,
            self.event_ms_per_s
        )
    }
}

/// The log in stretches of `every_ms`, one line each, from its first frame to its last.
pub(crate) fn timeline(frames: &[Frame], every_ms: u128) -> Vec<String> {
    let (Some(first), Some(last)) = (frames.first(), frames.last()) else { return Vec::new() };
    let mut lines = Vec::new();
    let mut from = first.at;
    while from <= last.at {
        let stats = stats(frames, from, from + every_ms);
        lines.push(format!("+{:>6.1} s: {stats}", (from - first.at) as f64 / 1e3));
        from += every_ms;
    }
    lines
}

/// The durations GPUI prints with `ZED_MEASUREMENTS=1` ("frame duration: 12.3ms": drawing and
/// presenting a frame, the GPU's or the software rasterizer's submission included), in ms, from
/// a window's standard error.
pub(crate) fn frame_durations(stderr: &str) -> Vec<f64> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("frame duration: "))
        .filter_map(|value| {
            let value = value.trim();
            let (number, scale) = if let Some(n) = value.strip_suffix("ms") {
                (n, 1.0)
            } else if let Some(n) = value.strip_suffix("µs") {
                (n, 1e-3)
            } else if let Some(n) = value.strip_suffix("ns") {
                (n, 1e-6)
            } else if let Some(n) = value.strip_suffix('s') {
                (n, 1e3)
            } else {
                return None;
            };
            number.parse::<f64>().ok().map(|n| n * scale)
        })
        .collect()
}

/// p50, p95 and max of `values` (ms), as text.
pub(crate) fn spread(values: &[f64]) -> String {
    if values.is_empty() {
        return "none".to_owned();
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at = |share: f64| {
        sorted[((share * sorted.len() as f64).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1)]
    };
    format!(
        "p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms (n {})",
        at(0.5),
        at(0.95),
        sorted[sorted.len() - 1],
        sorted.len()
    )
}
