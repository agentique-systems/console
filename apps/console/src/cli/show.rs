//! `console show <file|->` (spec §9.2): the reference CROP producer.
//!
//! Inside a kernel session (its environment names the session's CROP endpoint and token, spec
//! §9.1) the file becomes an item of the run that runs the command: an image (one asset), CSV,
//! TSV, or JSON as a table, Markdown, or text. Outside Console, or when the session takes no
//! rich output now, it prints the item's fallback text instead, so the command always shows
//! something.
//!
//! * The format is the `--as` option's, else the file name's extension, else what the bytes
//!   look like (an image's signature; JSON, told by its first [`SNIFF_BYTES`] without building
//!   anything of it); everything else is text. JSON that is no table is shown as text,
//!   pretty-printed. JSON is read once, when its item is made, and at most
//!   `console_crop::table::MAX_JSON_VALUES` values of it.
//! * The file's name, where it is shown (an image's fallback text, a message), loses its control
//!   characters, so that it cannot drive the terminal.
//! * A table, Markdown, or text that does not fit one CROP message (1 MB) is cut: a table to
//!   its leading rows with a last line that says how many were left out, a text at a line.
//! * An image is uploaded as an asset of at most 100 MB, in parts; its fallback text names the
//!   file, its format, and its size.
//! * Exit status 0 when the item was taken or the text printed (also when the endpoint was busy
//!   or the session takes no rich output now), 1 when the item became an error item or the
//!   endpoint refused the token, 2 for a file that cannot be read.

use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use console_crop::image::{self, ImageInfo};
use console_crop::message::{ItemMessage, normalize_text};
use console_crop::producer::{Producer, ProducerError};
use console_crop::table::{self, Table};
use console_crop::wire::{AssetDeclaration, MAX_JSON_BYTES};
use console_crop::{KIND_IMAGE, KIND_MARKDOWN, KIND_TABLE, KIND_TEXT, SCHEMA_VERSION};
use console_domain::limits::{MAX_ASSET_BYTES, MAX_CROP_MESSAGE_BYTES};
use console_platform::procenv::KERNEL_SESSION_VARIABLE;
use serde_json::{Value, json};

/// Most bytes of a table, Markdown, or text file that are read *(tunable)*: more never fits a
/// message, and a table is cut to fit one anyway.
pub const MAX_TEXT_INPUT: u64 = 16 * 1024 * 1024;

/// Room in a message for everything but the payload and the fallback text.
const ENVELOPE: usize = 4 * 1024;

/// Most bytes looked at to tell JSON from text *(tunable)*.
pub const SNIFF_BYTES: usize = 64 * 1024;

/// The arguments of `console show`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct ShowArgs {
    /// The file to show, or `-` for standard input.
    #[arg(value_name = "FILE|-")]
    pub path: PathBuf,
    /// Its format, when its name does not say it.
    #[arg(long = "as", value_enum, value_name = "FORMAT")]
    pub format: Option<Format>,
}

/// A format `console show` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// An image (PNG, JPEG, GIF, WebP).
    Image,
    /// Comma-separated values, the first record naming the columns.
    Csv,
    /// Tab-separated values, the first record naming the columns.
    Tsv,
    /// JSON: an array of objects, of arrays, or of values, or an object, as a table.
    Json,
    /// Markdown.
    Markdown,
    /// Plain text.
    Text,
}

impl Format {
    /// The format a file name's extension says.
    fn of_name(path: &Path) -> Option<Format> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match extension.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" => Format::Image,
            "csv" => Format::Csv,
            "tsv" | "tab" => Format::Tsv,
            "json" => Format::Json,
            "md" | "markdown" => Format::Markdown,
            "txt" | "log" | "text" => Format::Text,
            _ => return None,
        })
    }

    /// The format the bytes look like.
    fn of_bytes(bytes: &[u8]) -> Format {
        if image::sniff(bytes).is_some() {
            Format::Image
        } else if looks_like_json(bytes) {
            Format::Json
        } else {
            Format::Text
        }
    }
}

/// Whether `bytes` are an object or an array of JSON as far as their first [`SNIFF_BYTES`] go:
/// whole within them, or valid up to where they are cut.
fn looks_like_json(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(SNIFF_BYTES)];
    let first = prefix.iter().find(|byte| !byte.is_ascii_whitespace());
    if !matches!(first, Some(b'{' | b'[')) {
        return false;
    }
    match serde_json::from_slice::<Value>(prefix) {
        Ok(_) => true,
        Err(error) => error.is_eof() && prefix.len() < bytes.len(),
    }
}

/// What `console show` submits: an item, and the image it names, if any.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    /// The item message.
    pub item: ItemMessage,
    /// The image asset: its declaration and its bytes.
    pub asset: Option<(AssetDeclaration, Vec<u8>)>,
}

/// Why a file cannot be shown.
#[derive(Debug, thiserror::Error)]
pub enum ShowError {
    /// It cannot be read.
    #[error("{0}")]
    Read(#[from] std::io::Error),
    /// It is no image Console shows, or larger than an asset may be.
    #[error("{0}")]
    Image(String),
}

/// Reads at most `limit` bytes of `path` (`-`: standard input); whether there was more.
fn read_input(path: &Path, limit: u64) -> std::io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    let read = if path.as_os_str() == "-" {
        std::io::stdin().lock().take(limit + 1).read_to_end(&mut bytes)
    } else {
        std::fs::File::open(path)?.take(limit + 1).read_to_end(&mut bytes)
    };
    read?;
    let more = bytes.len() as u64 > limit;
    bytes.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok((bytes, more))
}

/// A name for the file in its fallback text and in messages, without control characters.
fn display_name(path: &Path) -> String {
    if path.as_os_str() == "-" {
        return "standard input".into();
    }
    let name = path
        .file_name()
        .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned());
    name.chars().filter(|c| !c.is_control()).collect()
}

/// `text` cut at a line feed (or a character) so that it takes at most `limit` bytes as a JSON
/// string, with a note when it was cut.
fn fit_text(text: &str, limit: usize) -> String {
    let encoded = |text: &str| serde_json::to_string(text).map_or(usize::MAX, |json| json.len());
    if encoded(text) <= limit {
        return text.to_owned();
    }
    let note = "\n... the rest is not shown";
    let mut cut = text.len().min(limit);
    loop {
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let head = &text[..cut];
        let head = head.rfind('\n').filter(|at| *at > cut / 2).map_or(head, |at| &head[..at]);
        let candidate = format!("{head}{note}");
        if encoded(&candidate) <= limit || cut == 0 {
            return candidate;
        }
        cut = cut * 9 / 10;
    }
}

/// The item for a table, cut to fit a message.
fn table_item(table: &Table) -> ItemMessage {
    let mut limit = MAX_CROP_MESSAGE_BYTES - ENVELOPE;
    loop {
        let fitted = table.fit(limit);
        let item = ItemMessage {
            kind: KIND_TABLE.into(),
            schema_version: SCHEMA_VERSION,
            fallback_text: fitted.fallback_text,
            payload: serde_json::from_str(&fitted.payload).unwrap_or(Value::Null),
            assets: Vec::new(),
        };
        if item.to_json().len() <= MAX_JSON_BYTES || limit < ENVELOPE {
            return item;
        }
        limit = limit * 9 / 10;
    }
}

/// An item whose fallback text is its content (`console.text`, `console.markdown`).
fn text_item(kind: &str, text: &str, cut: bool) -> ItemMessage {
    let mut text = normalize_text(text);
    if cut {
        text.push_str("\n... the rest is not shown");
    }
    ItemMessage {
        kind: kind.into(),
        schema_version: SCHEMA_VERSION,
        fallback_text: fit_text(
            &text,
            (MAX_JSON_BYTES - ENVELOPE).min(MAX_CROP_MESSAGE_BYTES - ENVELOPE),
        ),
        payload: json!({}),
        assets: Vec::new(),
    }
}

/// What `console show` submits for `path` (module documentation).
pub fn prepare(path: &Path, format: Option<Format>) -> Result<Shown, ShowError> {
    let named = format.or_else(|| Format::of_name(path));
    if named == Some(Format::Image) {
        return image_item(path);
    }
    // Standard input cannot be read twice: as much as an image may take, the first time.
    let stdin = path.as_os_str() == "-";
    let limit = if stdin && named.is_none() { MAX_ASSET_BYTES } else { MAX_TEXT_INPUT };
    let (mut bytes, mut cut) = read_input(path, limit)?;
    let format = match named {
        Some(format) => format,
        None => match Format::of_bytes(&bytes) {
            // An image whose name says nothing: read it again as one, whole.
            Format::Image if !stdin => return image_item(path),
            Format::Image => return image_of_bytes(&display_name(path), bytes, cut),
            other => other,
        },
    };
    if bytes.len() as u64 > MAX_TEXT_INPUT {
        bytes.truncate(usize::try_from(MAX_TEXT_INPUT).unwrap_or(usize::MAX));
        cut = true;
    }
    let text = String::from_utf8_lossy(&bytes);
    let item = match format {
        Format::Csv | Format::Tsv => {
            let delimiter = if format == Format::Csv { ',' } else { '\t' };
            match table::read_delimited(&text, delimiter) {
                Ok(table) => table_item(&table),
                Err(_) => text_item(KIND_TEXT, &text, cut),
            }
        }
        Format::Json => match table::read_json(&text) {
            Ok(table) => table_item(&table),
            Err(_) => {
                let pretty =
                    table::pretty_json(&text).unwrap_or_else(|_| text.clone().into_owned());
                text_item(KIND_TEXT, &pretty, cut)
            }
        },
        Format::Markdown => text_item(KIND_MARKDOWN, &text, cut),
        Format::Text | Format::Image => text_item(KIND_TEXT, &text, cut),
    };
    Ok(Shown { item, asset: None })
}

/// An image file, read whole (at most an asset's size).
fn image_item(path: &Path) -> Result<Shown, ShowError> {
    let (bytes, more) = read_input(path, MAX_ASSET_BYTES)?;
    image_of_bytes(&display_name(path), bytes, more)
}

fn image_of_bytes(name: &str, bytes: Vec<u8>, more: bool) -> Result<Shown, ShowError> {
    if more {
        return Err(ShowError::Image(format!("{name} is larger than {MAX_ASSET_BYTES} bytes")));
    }
    let Some(ImageInfo { media_type, width, height }) = image::sniff(&bytes) else {
        return Err(ShowError::Image(format!("{name} is no PNG, JPEG, GIF, or WebP image")));
    };
    let format = media_type.trim_start_matches("image/").to_ascii_uppercase();
    let size = match (width, height) {
        (Some(width), Some(height)) => format!(", {width}x{height} pixels"),
        _ => String::new(),
    };
    let fallback_text = format!("{name}: {format} image{size}, {} bytes", bytes.len());
    let mut payload = serde_json::Map::new();
    payload.insert("asset".into(), json!(0));
    if let (Some(width), Some(height)) = (width, height)
        && u64::from(width) * u64::from(height) <= console_crop::message::MAX_IMAGE_PIXELS
        && width <= console_crop::message::MAX_IMAGE_SIDE
        && height <= console_crop::message::MAX_IMAGE_SIDE
    {
        payload.insert("width".into(), json!(width));
        payload.insert("height".into(), json!(height));
    }
    let alt: String = name.chars().filter(|c| !c.is_control()).take(256).collect();
    payload.insert("alt".into(), json!(alt));
    let declaration = AssetDeclaration {
        name: "image".into(),
        media_type: media_type.into(),
        size: bytes.len() as u64,
    };
    Ok(Shown {
        item: ItemMessage {
            kind: KIND_IMAGE.into(),
            schema_version: SCHEMA_VERSION,
            fallback_text,
            payload: Value::Object(payload),
            assets: vec![declaration.name.clone()],
        },
        asset: Some((declaration, bytes)),
    })
}

/// What `console show` says inside a kernel session without a CROP endpoint.
pub const NO_CROP: &str = "console show: CROP is not available in this kernel session (a WSL \
                           kernel in fallback mode has none); shown as text";

/// The session's CROP endpoint and token, when the environment names both.
fn endpoint() -> Option<(String, String)> {
    let get = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    Some((get(console_crop::ENDPOINT_VARIABLE)?, get(console_crop::TOKEN_VARIABLE)?))
}

/// Submits `shown` to the endpoint `name` with `token`.
fn submit(
    name: &str,
    token: &str,
    shown: &Shown,
) -> Result<console_crop::producer::Taken, ProducerError> {
    let stream = console_platform::ipc::blocking::connect_crop(name)
        .map_err(|error| ProducerError::Io(std::io::Error::other(error.to_string())))?;
    let mut producer = Producer::start(stream, token)?;
    if let Some((declaration, bytes)) = &shown.asset {
        producer.asset(declaration, &mut bytes.as_slice())?;
    }
    producer.item(&shown.item.to_json())
}

/// Prints the fallback text.
fn print(shown: &Shown) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{}", shown.item.fallback_text);
    let _ = stdout.flush();
}

/// `console show` (module documentation).
#[must_use]
pub fn run(args: &ShowArgs) -> ExitCode {
    let shown = match prepare(&args.path, args.format) {
        Ok(shown) => shown,
        Err(error) => {
            eprintln!("console show: {error}");
            return ExitCode::from(2);
        }
    };
    let Some((name, token)) = endpoint() else {
        // Inside a kernel session that has no CROP endpoint (a WSL2 kernel in fallback mode,
        // spec §6.10), say why no item appears.
        if std::env::var_os(KERNEL_SESSION_VARIABLE).is_some_and(|id| !id.is_empty()) {
            eprintln!("{NO_CROP}");
        }
        print(&shown);
        return ExitCode::SUCCESS;
    };
    match submit(&name, &token, &shown) {
        Ok(taken) => match taken.error {
            None => ExitCode::SUCCESS,
            Some(reason) => {
                eprintln!("console show: Console shows it as an error: {reason}");
                ExitCode::FAILURE
            }
        },
        Err(ProducerError::Refused) => {
            eprintln!("console show: the session's CROP endpoint did not accept its token");
            print(&shown);
            ExitCode::FAILURE
        }
        Err(error) => {
            // Shown as text all the same.
            eprintln!("console show: {error}; shown as text");
            print(&shown);
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use console_crop::wire::Request;

    use super::*;

    fn temp_file(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::File::create(&path).unwrap().write_all(bytes).unwrap();
        (dir, path)
    }

    /// The message goes through the endpoint's own reading and checking.
    fn checks(shown: &Shown) -> Result<String, String> {
        let Ok(Request::Item(item)) = Request::parse(&shown.item.to_json()) else {
            return Err("not an item".into());
        };
        let assets: Vec<console_crop::message::AssetInfo<'_>> = shown
            .asset
            .iter()
            .map(|(declaration, _)| console_crop::message::AssetInfo {
                media_type: &declaration.media_type,
                size: declaration.size,
            })
            .collect();
        console_crop::message::check(&item, &assets)
    }

    #[test]
    fn a_csv_file_is_a_table_whose_fallback_text_is_its_cells() {
        let (_dir, path) = temp_file("results.csv", b"name,ms\nparse,12.4\nrender,8.1\n");
        let shown = prepare(&path, None).unwrap();
        assert_eq!(shown.item.kind, KIND_TABLE);
        assert_eq!(shown.item.fallback_text, "name\tms\nparse\t12.4\nrender\t8.1");
        assert!(checks(&shown).is_ok(), "{:?}", checks(&shown));
        assert!(shown.asset.is_none());
    }

    /// Numbers in exponent form do not grow: what `console show` sends and what the daemon
    /// stores (the same `console_crop::message::check`) are both as short as the file wrote them.
    #[test]
    fn numbers_in_exponent_form_are_as_short_on_the_wire_and_in_the_daemons_form() {
        let rows = vec![r#"{"n":1e15,"m":2.5e-7}"#; 2000].join(",");
        let file = format!("[{rows}]");
        let (_dir, path) = temp_file("exponents.json", file.as_bytes());
        let shown = prepare(&path, None).unwrap();
        assert_eq!(shown.item.kind, KIND_TABLE);
        let wire = String::from_utf8(shown.item.to_json()).unwrap();
        // The bytes as sent, not parsed again (parsing into a `Value` would write the numbers
        // out in full). The fallback text beside the payload writes numbers below 1e16 in full
        // for people to read (`table::Cell::text`), without a `.0`.
        let canonical = checks(&shown).unwrap();
        assert!(wire.contains(r#""rows":[[1e15,2.5e-7],"#), "{}", &wire[..300]);
        assert!(!wire.contains("1000000000000000.0"), "{}", &wire[..300]);
        assert!(canonical.contains("1e15") && !canonical.contains("1000000000000000"));
        // The payload the daemon stores is what the producer measured, and the message is that
        // payload and the fallback text (escaped) and a little more.
        assert!(canonical.len() <= file.len(), "{} > {}", canonical.len(), file.len());
        let room = canonical.len() + 2 * shown.item.fallback_text.len() + 1_000;
        assert!(wire.len() < room, "{} vs {}", wire.len(), room);
        // A second pass changes nothing: the daemon's form is a fixed point.
        let again = ItemMessage {
            payload: serde_json::from_str(&canonical).unwrap(),
            ..shown.item.clone()
        };
        let second = Shown { item: again, asset: None };
        assert_eq!(checks(&second).unwrap(), canonical);
    }

    #[test]
    fn formats_come_from_the_option_the_name_or_the_bytes() {
        let (_dir, path) = temp_file("data", br#"[{"a": 1}, {"a": 2}]"#);
        assert_eq!(prepare(&path, None).unwrap().item.kind, KIND_TABLE);
        let (_dir, path) = temp_file("notes.md", b"# Title\r\n\r\ntext");
        let shown = prepare(&path, None).unwrap();
        assert_eq!(
            (shown.item.kind.as_str(), shown.item.fallback_text.as_str()),
            (KIND_MARKDOWN, "# Title\n\ntext")
        );
        let (_dir, path) = temp_file("plain.csv", b"just text");
        assert_eq!(prepare(&path, Some(Format::Text)).unwrap().item.kind, KIND_TEXT);
        let (_dir, path) = temp_file("scalar.json", b"42");
        let shown = prepare(&path, None).unwrap();
        assert_eq!(
            (shown.item.kind.as_str(), shown.item.fallback_text.as_str()),
            (KIND_TEXT, "42")
        );
        assert!(checks(&shown).is_ok());
    }

    #[test]
    fn an_image_is_an_asset_with_a_fallback_text_that_describes_it() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        let (_dir, path) = temp_file("chart.png", &png);
        let shown = prepare(&path, None).unwrap();
        assert_eq!(shown.item.kind, KIND_IMAGE);
        assert_eq!(
            shown.item.fallback_text,
            format!("chart.png: PNG image, 640x480 pixels, {} bytes", png.len())
        );
        let (declaration, bytes) = shown.asset.clone().unwrap();
        assert_eq!(
            (declaration.media_type.as_str(), bytes.len() as u64),
            ("image/png", declaration.size)
        );
        assert_eq!(
            checks(&shown),
            Ok(r#"{"asset":0,"width":640,"height":480,"alt":"chart.png"}"#.into())
        );
        let (_dir, path) = temp_file("fake.png", b"not an image");
        assert!(matches!(prepare(&path, None), Err(ShowError::Image(_))));
    }

    #[test]
    fn a_large_table_or_text_is_cut_to_fit_one_message() {
        let mut csv = String::from("n,text\n");
        for n in 0..200_000 {
            csv.push_str(&format!("{n},\"line\tof text {n}\"\n"));
        }
        let (_dir, path) = temp_file("big.csv", csv.as_bytes());
        let shown = prepare(&path, None).unwrap();
        assert!(shown.item.to_json().len() <= MAX_JSON_BYTES);
        assert!(shown.item.fallback_text.ends_with("more rows not shown"));
        assert!(checks(&shown).is_ok());
        let text = "a line of text\n".repeat(200_000);
        let (_dir, path) = temp_file("big.txt", text.as_bytes());
        let shown = prepare(&path, None).unwrap();
        assert!(shown.item.to_json().len() <= MAX_JSON_BYTES);
        assert!(shown.item.fallback_text.ends_with("the rest is not shown"));
    }

    #[test]
    fn json_is_told_by_its_first_bytes_and_names_lose_control_characters() {
        let big = format!("[{}]", vec!["[1]"; 100_000].join(","));
        assert!(big.len() > SNIFF_BYTES);
        assert_eq!(Format::of_bytes(big.as_bytes()), Format::Json);
        assert_eq!(Format::of_bytes(b"  [1]\n"), Format::Json);
        assert_eq!(Format::of_bytes(b"[1, 2"), Format::Text, "cut short");
        assert_eq!(Format::of_bytes(b"{\"a\": 1} and more"), Format::Text);
        assert_eq!(Format::of_bytes(b"plain"), Format::Text);
        assert_eq!(display_name(Path::new("a\u{1b}[2Jb\u{7}.png")), "a[2Jb.png");
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
        let name = display_name(Path::new("x\u{1b}]0;title\u{7}.png"));
        let shown = image_of_bytes(&name, png, false).unwrap();
        let text = &shown.item.fallback_text;
        assert!(!text.chars().any(char::is_control), "{text:?}");
    }

    #[test]
    fn a_missing_file_is_an_error() {
        assert!(matches!(prepare(Path::new("no-such-file.csv"), None), Err(ShowError::Read(_))));
    }
}
