//! Scenario J on the Linux desktop (spec §9.1-§9.5, §18 Scenario J): the checks of
//! `tests/scenarios.ps1 -Scenario J`, with bash for PowerShell, read through AT-SPI.
//!
//! `console show results.csv` is a table attached to that run, sorted by a click on a header and
//! by the keyboard, copied as tab-separated text (CLIPBOARD read back from the X server), its
//! fallback text found by find; an image is decoded and shown; a broken image, an image over 50
//! megapixels, and an invalid payload sent straight to the session's CROP endpoint (a Unix
//! socket, by `python3`) are error items showing their fallback text, and the window and the
//! daemon go on; a CSV output offers its table view, and JSON over the cell cap offers none.
//! Screenshots `j-1-table`, `j-2-sorted`, `j-3-error`, `j-4-rendered`.

use super::atspi::Node;
use super::desktop::Kind;
use super::driver::{Driver, pause, starting, wait_for, wait_until};
use super::x11::X11;

/// The text of a node: its Text interface when it has any, else its name.
pub(crate) fn shown(d: &Driver, node: &Node) -> String {
    d.text(node).filter(|text| !text.is_empty()).unwrap_or_else(|| node.name.clone())
}

/// A typed output item shown: its id and its name (`Table`, `Image`, `Error…`).
struct Item {
    id: String,
    name: String,
}

/// The typed output items shown, in tree order.
fn items(d: &Driver) -> Vec<Item> {
    d.matching(None, |id| {
        id.strip_prefix("console.item.").is_some_and(|rest| {
            !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        })
    })
    .into_iter()
    .map(|node| Item { id: node.id["console.item.".len()..].to_owned(), name: node.name })
    .collect()
}

fn new_items(d: &Driver, before: &[String]) -> Vec<Item> {
    items(d).into_iter().filter(|item| !before.contains(&item.id)).collect()
}

fn ids(d: &Driver) -> Vec<String> {
    items(d).into_iter().map(|item| item.id).collect()
}

/// The text of the cell at `row`, `column` of the grid of `item`.
fn cell_text(d: &Driver, item: &str, row: usize, column: usize) -> String {
    d.name_of(&format!("console.item.{item}.row.{row}.col.{column}"))
}

fn column(d: &Driver, item: &str, row_count: usize, column: usize) -> Vec<String> {
    (0..row_count).map(|row| cell_text(d, item, row, column)).collect()
}

/// A PNG of `width` × `height` pixels, steel blue with a gold disc, in stored (uncompressed)
/// deflate blocks: no encoder is needed.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut raw = Vec::new();
    for y in 0..height {
        raw.push(0);
        for x in 0..width {
            let (dx, dy) = (x as i64 - width as i64 / 2, y as i64 - height as i64 / 2);
            let inside = dx * dx * 4 + dy * dy * 4 < (height as i64 * height as i64) / 2;
            raw.extend_from_slice(if inside { &[255, 215, 0] } else { &[70, 130, 180] });
        }
    }
    let mut zlib = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (n, block) in blocks.iter().enumerate() {
        zlib.push(u8::from(n + 1 == blocks.len()));
        zlib.extend_from_slice(&(block.len() as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &raw {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    for (kind, data) in [(&b"IHDR"[..], &ihdr[..]), (b"IDAT", &zlib[..]), (b"IEND", &[][..])] {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    }
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// A client of the session's CROP endpoint that sends a table whose columns are no list.
const INVALID: &str = r#"import os, socket, struct
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["CONSOLE_CROP_ENDPOINT"])
def frame():
    head = b""
    while len(head) < 5:
        head += s.recv(5 - len(head))
    n = struct.unpack("<i", head[1:])[0]
    body = b""
    while len(body) < n:
        body += s.recv(n - len(body))
    return body.decode()
s.sendall(os.environ["CONSOLE_CROP_TOKEN"].encode() + b"\n")
frame()
body = b'{"crop":1,"kind":"console.table","schema_version":1,"fallback_text":"broken-table fallback: name ms","payload":{"columns":"no list"}}'
s.sendall(b"J" + struct.pack("<i", len(body)) + body)
print(frame())
"#;

/// Runs Scenario J; returns the number of failed checks (0: all passed).
pub(crate) fn run(d: &mut Driver) -> usize {
    if d.desktop.kind == Kind::Sway {
        println!("SKIP: Scenario J runs on X11");
        return 0;
    }
    if !d.start() {
        d.check("J", "the window opens", false, "no window or no accessibility tree");
        return d.finish();
    }
    scenario_j(d);
    d.finish()
}

fn clipboard_text() -> String {
    match X11::connect().and_then(|x| x.selection("CLIPBOARD")) {
        Ok(Some(text)) => text,
        Ok(None) => "(no owner)".to_owned(),
        Err(error) => format!("(unreadable: {error:#})"),
    }
}

fn scenario_j(d: &mut Driver) {
    let header = wait_for(180, || {
        let name = d.name_of("console.pane.header");
        (name.contains("bash") && !starting(&name)).then_some(name)
    });
    d.check(
        "J",
        "a notebook opens with the default profile's kernel",
        header.is_some(),
        d.name_of("console.pane.header"),
    );
    if header.is_none() {
        return;
    }
    let work = d.setup.out.join("j");
    let _ = std::fs::create_dir_all(&work);
    let write = |name: &str, bytes: &[u8]| std::fs::write(work.join(name), bytes);
    let _ =
        write("results.csv", b"name,duration_ms\nparse,12.4\nrender,8.1\nlayout,30.5\nalpha,2\n");
    let _ = write("chart.png", &png(160, 90));
    let _ = write("broken.png", b"\x89PNG\r\n\x1a\nnot an image");
    // A PNG whose header says 20,000 x 20,000 pixels (400 megapixels).
    let _ = write(
        "huge.png",
        &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, 0,
            0, 0x4E, 0x20, 0, 0, 0x4E, 0x20, 8, 6, 0, 0, 0, 0, 0, 0, 0,
        ],
    );
    let _ = write("invalid.py", INVALID.as_bytes());
    // One object of 1,024 keys, then 1,000 empty ones: 15 KB that would be a million cells.
    let keys: Vec<String> = (0..1024).map(|n| format!("\"c{n}\":0")).collect();
    let _ =
        write("wide.json", format!("[{{{}}}{}]", keys.join(","), ",{}".repeat(1000)).as_bytes());

    let cli = d.setup.exe.with_file_name("console");
    let cd = d.run_in(None, &format!("cd '{}'", work.display()), 60);
    d.check("J", "the scenario directory", cd.as_ref().is_some_and(|h| h.is("succeeded")), "");
    let function = format!("console() {{ '{}' \"$@\"; }}", cli.display());
    let _ = d.run_in(None, &function, 60);

    // The table, attached to the run that ran `console show`.
    let before = ids(d);
    let show = d.run_in(None, "console show results.csv", 60);
    d.check(
        "J",
        "console show results.csv runs",
        show.as_ref().is_some_and(|h| h.is("succeeded")),
        show.as_ref().map(|h| h.label.clone()).unwrap_or_default(),
    );
    let Some(show) = show else { return };
    let table = wait_for(20, || new_items(d, &before).into_iter().rfind(|i| i.name == "Table"));
    let grid = table
        .as_ref()
        .and_then(|t| wait_for(20, || d.by_id(&format!("console.item.{}.grid", t.id))));
    d.check(
        "J",
        "a table item is shown, as a grid with headers",
        grid.is_some(),
        grid.as_ref().map(|g| g.name.clone()).unwrap_or_default(),
    );
    let (Some(table), Some(grid)) = (table, grid) else { return };
    let table = table.id;
    let cell_top = d.by_id(&format!("console.cell.{}.header", show.cell)).and_then(|n| d.rect(&n));
    let grid_top = d.rect(&grid);
    d.check(
        "J",
        "the table is in the cell of the run that made it",
        matches!((&cell_top, &grid_top), (Some(c), Some(g)) if g.y > c.y),
        format!("header at {:?}, table at {:?}", cell_top.map(|r| r.y), grid_top.map(|r| r.y)),
    );
    let first = wait_for(10, || Some(cell_text(d, &table, 0, 0)).filter(|t| t == "parse"));
    let columns = (
        d.name_of(&format!("console.item.{table}.col.0")),
        d.name_of(&format!("console.item.{table}.col.1")),
    );
    d.check(
        "J",
        "its columns and rows come from the CSV, in its order",
        first.is_some() && columns.0.starts_with("name") && columns.1.starts_with("duration_ms"),
        format!("columns: {}, {}; first row: {}", columns.0, columns.1, cell_text(d, &table, 0, 0)),
    );
    d.shot("j-1-table");

    // Sorted by a click on a header: duration ascending.
    d.click_id(&format!("console.item.{table}.col.1"), 10);
    let by_duration = wait_until(10, || {
        cell_text(d, &table, 0, 0) == "alpha" && cell_text(d, &table, 3, 0) == "layout"
    });
    d.check(
        "J",
        "a click on a header sorts by it (ascending)",
        by_duration,
        format!("rows: {}", column(d, &table, 4, 0).join(", ")),
    );
    // By the keyboard: Left to the names, Enter twice (ascending, then descending).
    d.keys("Left");
    d.keys("Return");
    d.keys("Return");
    let by_name = wait_until(10, || {
        cell_text(d, &table, 0, 0) == "render" && cell_text(d, &table, 3, 0) == "alpha"
    });
    d.check(
        "J",
        "Left and Enter sort by the names, descending on the second Enter",
        by_name,
        format!("rows: {}", column(d, &table, 4, 0).join(", ")),
    );
    d.shot("j-2-sorted");
    d.keys("ctrl+c");
    let copied = wait_for(5, || {
        let text = clipboard_text();
        text.starts_with("name\tduration_ms").then_some(text)
    });
    let copied_text = copied.clone().unwrap_or_else(clipboard_text);
    d.check(
        "J",
        "Ctrl+C copies the table as tab-separated text, as sorted",
        copied.as_ref().is_some_and(|t| {
            t.starts_with("name\tduration_ms\r\nrender\t8.1")
                || t.starts_with("name\tduration_ms\nrender\t8.1")
        }),
        copied_text,
    );

    // Find hits the table's fallback text.
    d.keys("ctrl+f");
    d.type_text("layout");
    let found = wait_for(15, || {
        let node = d.by_id("console.pane.find.status")?;
        let text = format!("{} {}", node.name, d.text(&node).unwrap_or_default());
        text.contains("typed result").then_some(text)
    });
    d.check(
        "J",
        "find in the window hits the fallback text of the table",
        found.is_some(),
        found.unwrap_or_else(|| d.name_of("console.pane.find.status")),
    );
    d.keys("Escape");
    wait_until(5, || d.editor_focused(None));

    // An image, decoded off the window's thread and named by its fallback text.
    let before = ids(d);
    let shown_run = d.run_in(None, "console show chart.png", 60);
    let image = wait_for(20, || new_items(d, &before).into_iter().rfind(|i| i.name == "Image"));
    let pixels = image.as_ref().and_then(|i| {
        wait_for(20, || {
            let node = d.by_id(&format!("console.item.{}.image", i.id))?;
            (d.rect(&node)?.height >= 60).then_some(node)
        })
    });
    d.check(
        "J",
        "an image is decoded and shown, named by its fallback text",
        pixels.as_ref().is_some_and(|n| n.name.contains("chart.png: PNG image, 160x90")),
        format!(
            "{}; {}",
            pixels.as_ref().map(|n| n.name.clone()).unwrap_or_default(),
            shown_run.map(|h| h.label).unwrap_or_default()
        ),
    );

    // Error items: a broken image, one over 50 megapixels, an invalid payload.
    let before = ids(d);
    let bad = d.run_in(None, "console show broken.png", 60);
    let over = d.run_in(None, "console show huge.png", 60);
    let raw = d.run_in(None, "python3 invalid.py", 60);
    let errors = wait_for(30, || {
        let found: Vec<Item> =
            new_items(d, &before).into_iter().filter(|i| i.name.starts_with("Error")).collect();
        (found.len() >= 3).then_some(found)
    });
    let names: Vec<String> = new_items(d, &before).into_iter().map(|i| i.name).collect();
    let labels: Vec<String> = [&bad, &over, &raw]
        .iter()
        .map(|h| h.as_ref().map(|h| h.label.clone()).unwrap_or_default())
        .collect();
    d.check(
        "J",
        "a broken image, one over 50 megapixels, and an invalid payload are error items",
        errors.as_ref().is_some_and(|e| e.len() >= 3),
        format!("{}; runs: {}", names.join(" | "), labels.join(" / ")),
    );
    let texts: Vec<String> = errors
        .iter()
        .flatten()
        .filter_map(|e| d.by_id(&format!("console.item.{}.row.0", e.id)))
        .map(|row| shown(d, &row))
        .collect();
    let all = texts.join(" | ");
    d.check(
        "J",
        "each error item shows its fallback text",
        all.contains("broken.png")
            && all.contains("huge.png: PNG image, 20000x20000")
            && all.contains("broken-table fallback"),
        all,
    );
    d.check(
        "J",
        "the over-limit image says why",
        names.join(" | ").contains("50 megapixels"),
        names.join(" | "),
    );
    d.shot("j-3-error");
    let alive = d.run_in(None, "echo alive", 60);
    let still = alive
        .as_ref()
        .and_then(|h| wait_for(15, || d.output_of(None, &h.cell).filter(|o| o.contains("alive"))));
    d.check(
        "J",
        "the window and the daemon go on",
        still.is_some() && d.pid().is_some(),
        alive.map(|h| h.label).unwrap_or_default(),
    );

    // A CSV output offers its table view (spec §9.3); the plain output stays the default.
    let cat = d.run_in(None, "cat results.csv", 60);
    let switch = cat
        .as_ref()
        .and_then(|h| wait_for(20, || d.by_id(&format!("console.cell.{}.view-switch", h.cell))));
    d.check(
        "J",
        "a finished CSV output offers \"View as table\"",
        switch.as_ref().is_some_and(|n| n.name.contains("View as table")),
        switch.as_ref().map(|n| n.name.clone()).unwrap_or_default(),
    );
    if let (Some(switch), Some(cat)) = (switch, cat) {
        let plain = wait_for(10, || {
            d.output_of(None, &cat.cell).filter(|text| text.contains("parse,12.4"))
        })
        .unwrap_or_default();
        d.click(&switch);
        let rendered =
            wait_for(10, || d.by_id(&format!("console.cell.{}.rendered.grid", cat.cell)));
        d.check(
            "J",
            "the table view replaces the output when switched on",
            rendered.is_some() && plain.contains("parse,12.4"),
            rendered.map(|n| n.name).unwrap_or_default(),
        );
        d.shot("j-4-rendered");
    }

    // JSON over the cells a table may have: no view is offered, and the window goes on. The
    // switch has the keyboard after its click: back to the input editor.
    if let Some(pane) = d.panes().first().map(|p| p.id.clone()) {
        d.focus_editor(&pane);
    }
    let wide = d.run_in(None, "cat wide.json", 60);
    pause(3000);
    let offered =
        wide.as_ref().and_then(|h| d.by_id(&format!("console.cell.{}.view-switch", h.cell)));
    let after = d.run_in(None, "echo still-alive", 60);
    let alive = after.as_ref().and_then(|h| {
        wait_for(15, || d.output_of(None, &h.cell).filter(|o| o.contains("still-alive")))
    });
    d.check(
        "J",
        "JSON over the cell cap offers no view, and the window goes on",
        wide.is_some() && offered.is_none() && alive.is_some() && d.pid().is_some(),
        format!(
            "{}; offered: {}",
            wide.map(|h| h.label).unwrap_or_default(),
            offered.map(|n| n.name).unwrap_or_default()
        ),
    );
}
