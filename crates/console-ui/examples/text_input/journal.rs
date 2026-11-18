//! The app's event log: one JSON object per line, flushed after every line, so that the driver
//! can read it while the app runs.

use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde_json::{Value, json};

struct Journal {
    file: Mutex<File>,
    start: Instant,
}

static JOURNAL: OnceLock<Journal> = OnceLock::new();

/// Creates the log file. Lines written before this are dropped.
pub(crate) fn init(path: &Path) -> std::io::Result<()> {
    let file = File::create(path)?;
    // A second call keeps the first file: the app opens its log once.
    let _ = JOURNAL.set(Journal { file: Mutex::new(file), start: Instant::now() });
    Ok(())
}

/// Writes one line: `fields` plus `kind` and `t` (milliseconds since `init`).
pub(crate) fn write(kind: &str, fields: Value) {
    let Some(journal) = JOURNAL.get() else {
        return;
    };
    let mut line = match fields {
        Value::Object(map) => map,
        other => {
            let mut map = serde_json::Map::new();
            map.insert("value".into(), other);
            map
        }
    };
    let millis = journal.start.elapsed().as_secs_f64() * 1000.0;
    line.insert("t".into(), json!((millis * 10.0).round() / 10.0));
    line.insert("kind".into(), json!(kind));
    let text = Value::Object(line).to_string();
    if let Ok(mut file) = journal.file.lock() {
        // A failed write loses evidence but must not stop the app; the driver reports a
        // missing line as a failed check.
        let _ = writeln!(file, "{text}");
        let _ = file.flush();
    }
}
