//! Spike S in the window on Linux (spec §1.5 M-06, §19.2; M3 plan decision 12): a notebook of
//! 1,000 cells and one of 10,000 cells, each cell with 100 output lines (1,000,000 in the large
//! one), written into the daemon's store before it starts (`console_benchmarks::fixture`), are
//! scrolled with the mouse wheel in the real window while its frame timer
//! (`console_ui::profile`) records each frame's CPU time.
//!
//! For each notebook: the wheel up from its end (200 notches, one every 25 ms), "Go to the start
//! of the notebook" (distant history: the time until its first cell's output shows), the wheel
//! down from its start, and the screen probe: a flick of three notches 10 ms apart (GPUI takes
//! the wheel from XInput 2's scroll valuators, whose first change after a pause can set its
//! reference without scrolling), and the time until the pane's pixels
//! change. M-06's targets (p95 ≤ 16.7 ms, no frame over 50 ms) and "flat from 1,000 to 10,000
//! cells" are reported on the frames inside each part, not checked: on a desktop builder the
//! frame is CPU time beside a software rasterizer (indicative, decision 12).

use std::time::{Duration, Instant};

use console_benchmarks::fixture::{Notebook, line_text, write_notebook};
use console_platform::dirs::Dirs;
use console_protocol::Channel;

use super::driver::{Driver, pause, wait_for, wait_until};
use super::frames::{self, LOG_VAR, Stats};
use super::procs;
use super::x11::{X11, differing};

/// The two notebooks: name, cells.
const NOTEBOOKS: [(&str, usize); 2] = [("Scale 1k", 1_000), ("Scale 10k", 10_000)];
/// Output lines of every cell.
const LINES_PER_CELL: u64 = 100;
/// Wheel notches of each scroll, and the pause between them.
const NOTCHES: u32 = 200;
const NOTCH_EVERY_MS: u32 = 25;
/// Screen-probe samples of one flick each.
const PROBES: usize = 20;

/// Runs the scale scenario; returns the failed checks.
pub(crate) fn run(d: &mut Driver) -> usize {
    let Ok(channel) = Channel::new(d.setup.channel.clone()) else {
        let channel = d.setup.channel.clone();
        d.check("S", "the run's channel", false, channel);
        return d.finish();
    };
    let root = consoled::store_root(&Dirs::under_root(&d.setup.data_dir, &channel).data);
    let at = (frames::now_ms() as u64).saturating_sub(24 * 3_600_000);
    let mut written = Vec::new();
    for (name, cells) in NOTEBOOKS {
        let started = Instant::now();
        let notebook = Notebook { name: name.to_owned(), cells, lines_per_cell: LINES_PER_CELL };
        match write_notebook(&root, &notebook, at) {
            Ok(done) => {
                d.log(format!(
                    "fixture {name}: {cells} cells, {} lines, {:.1} MB in {:.1} s",
                    done.lines,
                    done.bytes as f64 / 1e6,
                    started.elapsed().as_secs_f64()
                ));
                written.push((name, cells, done));
            }
            Err(error) => {
                d.check("S", "the notebooks are written into the store", false, error.to_string());
                return d.finish();
            }
        }
    }
    let log = d.setup.out.join("logs").join("frames.log");
    d.env.push((LOG_VAR.to_owned(), log.display().to_string()));
    d.env.push(("ZED_MEASUREMENTS".to_owned(), "1".to_owned()));
    if !d.start() {
        d.check("S", "the window opens", false, "");
        return d.finish();
    }
    let x = match X11::connect() {
        Ok(x) => x,
        Err(error) => {
            d.check("S", "the X server for the screen probe", false, format!("{error:#}"));
            return d.finish();
        }
    };
    let pid = d.pid();
    let rss = || pid.map_or(0, procs::resident) >> 20;
    d.log(format!("the window's resident memory at the start: {} MiB", rss()));
    let mut parts: Vec<(String, u128, u128)> = Vec::new();
    for (name, cells, done) in &written {
        let shown = d.click_id(&format!("console.sidebar.view.{}", done.view), 30);
        let pane = wait_for(60, || d.panes().into_iter().find(|p| p.header.contains(name)));
        d.check(
            "S",
            &format!("{name}: its view shows its notebook"),
            shown && pane.is_some(),
            d.pane_headers(),
        );
        let Some(pane) = pane else { continue };
        let last = line_text(cells - 1, LINES_PER_CELL - 1);
        let at_end =
            wait_until(60, || d.all_outputs().iter().any(|(_, text)| text.contains(&last)));
        d.check(
            "S",
            &format!("{name}: the pane opens at the end, its last line shown"),
            at_end,
            "",
        );
        let (ox, oy) = d.screen_point(pane.rect.x, pane.rect.y);
        let (cx, cy) = (ox + pane.rect.width / 2, oy + pane.rect.height / 2);

        let from = frames::now_ms();
        d.desktop.wheel_burst(cx, cy, false, NOTCHES, NOTCH_EVERY_MS);
        let to = frames::now_ms();
        parts.push((format!("{name}: the wheel up from the end"), from, to));
        pause(500);

        let first = line_text(0, 0);
        let asked = Instant::now();
        let from = frames::now_ms();
        let jumped = palette_command(d, "Go to the start of the notebook");
        let at_start = jumped
            && wait_until(30, || d.all_outputs().iter().any(|(_, text)| text.contains(&first)));
        let took = asked.elapsed();
        let to = frames::now_ms();
        parts.push((format!("{name}: to the start"), from, to));
        d.check(
            "S",
            &format!("{name}: \"Go to the start of the notebook\" shows its first cell's output"),
            at_start,
            format!("{:.2} s after the command, AT-SPI polling included", took.as_secs_f64()),
        );
        d.checks.figure(&format!("{name} to the start s"), format!("{:.2}", took.as_secs_f64()));
        pause(500);

        let from = frames::now_ms();
        d.desktop.wheel_burst(cx, cy, true, NOTCHES, NOTCH_EVERY_MS);
        let to = frames::now_ms();
        parts.push((format!("{name}: the wheel down from the start"), from, to));
        pause(500);

        let probe = probe_scroll(&x, cx, cy, &d.desktop);
        d.log(format!(
            "{name}: screen probe, a flick of the wheel to the pane's pixels changing: {}; {} lost",
            frames::spread(&probe.0),
            probe.1
        ));
        d.checks.figure(&format!("{name} probe"), frames::spread(&probe.0));
        d.log(format!("{name}: the window's resident memory {} MiB", rss()));
        d.shot(&format!("s-{}", name.replace(' ', "-").to_lowercase()));
    }

    // The frames of each part, and M-06 on them.
    pause(1_000);
    let all = frames::read(&log);
    d.check("S", "the window's frame log has frames", !all.is_empty(), log.display().to_string());
    let mut scrolls: Vec<(String, Stats)> = Vec::new();
    for (part, from, to) in &parts {
        let stats = frames::stats(&all, *from, *to);
        d.log(format!("frames, {part}: {stats}"));
        d.checks.figure(&format!("frames {part}"), &stats);
        d.log(format!(
            "TARGET {} M-06 (CPU frame time, indicative), {part}: p95 {:.2} ms, max {:.2} ms",
            if stats.meets_m06() { "met" } else { "NOT met" },
            stats.p95,
            stats.max
        ));
        if part.contains("wheel") {
            scrolls.push((part.clone(), stats));
        }
    }
    for kind in ["up from the end", "down from the start"] {
        let small = scrolls.iter().find(|(p, _)| p.starts_with("Scale 1k:") && p.contains(kind));
        let large = scrolls.iter().find(|(p, _)| p.starts_with("Scale 10k:") && p.contains(kind));
        if let (Some((_, small)), Some((_, large))) = (small, large) {
            let flat = large.p95 <= small.p95 * 1.5 + 1.0;
            d.log(format!(
                "TARGET {} M-06 flat from 1,000 to 10,000 cells, the wheel {kind}: p95 {:.2} ms \
                 against {:.2} ms",
                if flat { "met" } else { "NOT met" },
                large.p95,
                small.p95
            ));
        }
    }
    let stderr = std::fs::read_to_string(d.stdio_log()).unwrap_or_default();
    d.log(format!(
        "GPUI's frame duration (draw and present, ZED_MEASUREMENTS), the whole run: {}",
        frames::spread(&frames::frame_durations(&stderr))
    ));
    d.finish()
}

/// Ctrl+Shift+P, `query`, Enter.
fn palette_command(d: &Driver, query: &str) -> bool {
    d.keys("ctrl+shift+p");
    if !wait_until(10, || d.by_id("console.palette").is_some()) {
        return false;
    }
    d.type_text(query);
    pause(300);
    d.keys("Return");
    wait_until(10, || d.by_id("console.palette").is_none())
}

/// A flick of the wheel down (three notches) at a time over the pane at (`x`, `y`), and the time
/// until a box of
/// the pane around that point shows other pixels (at most 2 s each); returns the times and the
/// notches whose change did not show.
fn probe_scroll(x: &X11, cx: i32, cy: i32, desktop: &super::desktop::Desktop) -> (Vec<f64>, usize) {
    let (bx, by, w, h) = ((cx - 200) as i16, (cy - 60) as i16, 400u16, 120u16);
    let mut times = Vec::new();
    let mut lost = 0;
    desktop.point(cx, cy);
    for _ in 0..PROBES {
        let Ok(before) = x.grab(bx, by, w, h) else { continue };
        let started = Instant::now();
        desktop.wheel_burst(cx, cy, true, 3, 10);
        let mut seen = None;
        while started.elapsed() < Duration::from_secs(2) {
            if x.grab(bx, by, w, h).is_ok_and(|now| differing(&now, &before) > 0) {
                seen = Some(started.elapsed().as_secs_f64() * 1e3);
                break;
            }
        }
        match seen {
            Some(ms) => times.push(ms),
            None => lost += 1,
        }
        pause(250);
    }
    (times, lost)
}
