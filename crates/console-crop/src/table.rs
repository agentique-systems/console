//! Tables: the `console.table` payload (spec §9.1), and the readers that turn CSV, TSV, and JSON
//! into one for `console show` (spec §9.2).
//!
//! ```json
//! {"columns": [{"name": "name", "type": "string"}, {"name": "duration_ms", "type": "number"}],
//!  "rows": [["parse", 12.4], ["render", 8.1]]}
//! ```
//!
//! A table has 1 to [`MAX_COLUMNS`] columns, each with a name and a type, and rows of exactly one
//! cell per column. A cell is `null` or a value of its column's type: a string (no control
//! characters but tab and line feed), a finite number, or a boolean.
//!
//! The readers are lenient where files are: the first record of CSV and TSV is the header, a
//! short record gets empty cells, a long one adds columns, and each column's type is the one
//! all its values share (numbers written as JSON writes them, `true` and `false`), else string.
//! Everything they read is bounded by the input, which `console show` bounds in turn.

use std::cell::Cell as Counter;
use std::collections::HashMap;

use serde::Serialize;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde_json::Value;

/// Most columns a table has *(tunable)*.
pub const MAX_COLUMNS: usize = 1024;

/// Longest column name, in bytes *(tunable)*.
pub const MAX_COLUMN_NAME_BYTES: usize = 1024;

/// Most rows a table has *(tunable)*; a payload of 1 MB holds far fewer.
pub const MAX_ROWS: usize = 1_000_000;

/// Most JSON values [`read_json`] and [`pretty_json`] read *(tunable)*: what is read is held in
/// memory, a few dozen bytes a value, and a table of 1 MB holds far fewer.
pub const MAX_JSON_VALUES: usize = 2_000_000;

/// Most cells (rows × columns, short rows counted at the full width) the readers make
/// *(tunable)*: a short input can name many columns once and then many rows of none, and every
/// row is as wide as the widest. Checked before any row is made, so an input over it costs no
/// more than its own size.
pub const MAX_CELLS: usize = 1_000_000;

/// A column's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ColumnType {
    /// Text.
    String,
    /// Finite numbers.
    Number,
    /// `true` and `false`.
    Boolean,
}

impl ColumnType {
    fn parse(name: &str) -> Option<ColumnType> {
        match name {
            "string" => Some(ColumnType::String),
            "number" => Some(ColumnType::Number),
            "boolean" => Some(ColumnType::Boolean),
            _ => None,
        }
    }
}

/// A column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Column {
    /// Its name.
    pub name: String,
    /// Its type.
    #[serde(rename = "type")]
    pub ty: ColumnType,
}

/// A cell.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    /// No value.
    Null,
    /// A boolean.
    Boolean(bool),
    /// A finite number.
    Number(f64),
    /// Text.
    String(String),
}

impl Serialize for Cell {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Cell::Null => serializer.serialize_unit(),
            Cell::Boolean(value) => serializer.serialize_bool(*value),
            Cell::Number(value) => serialize_number(*value, serializer),
            Cell::String(value) => serializer.serialize_str(value),
        }
    }
}

/// A number as JSON: the shortest of its plain and its exponent form (`1e15`, not
/// `1000000000000000`; `12`, not `12.0`), so that a number takes at most two bytes more than the
/// producer wrote (`1001E7` has no shorter form than `1.001e10`).
pub(crate) fn serialize_number<S: Serializer>(
    value: f64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if value.fract() == 0.0 && value.abs() < SMALL_WHOLE {
        // The common case, whose plain form is the shortest, without an allocation.
        #[allow(clippy::cast_possible_truncation, reason = "whole and below a thousand")]
        return serializer.serialize_i64(value as i64);
    }
    let raw = serde_json::value::RawValue::from_string(json_number_text(value))
        .map_err(<S::Error as serde::ser::Error>::custom)?;
    raw.serialize(serializer)
}

/// Whole numbers below this are plain in JSON (`999` is no longer than `9.99e2`).
const SMALL_WHOLE: f64 = 1000.0;

/// The text of a finite number in JSON: the shorter of its plain form and its exponent form
/// (the plain one when they are as long), each the shortest digits that read back as the same
/// double.
fn json_number_text(value: f64) -> String {
    let plain = value.to_string();
    let exponent = format!("{value:e}");
    if exponent.len() < plain.len() { exponent } else { plain }
}

impl Cell {
    /// The cell as the fallback text shows it: tabs and line breaks become spaces.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Cell::Null => String::new(),
            Cell::Boolean(value) => value.to_string(),
            Cell::Number(value) => number_text(*value),
            Cell::String(value) => value.replace(['\t', '\n', '\r'], " "),
        }
    }
}

/// A number as text: an integral value without a fraction (`3`, `1000`), and a magnitude below
/// 1e-6 or from 1e16 in exponent form when that is shorter (`1e300`, not 301 digits), so that
/// the text of a number is never many times longer than the number a producer wrote.
fn number_text(value: f64) -> String {
    // `Display` writes the shortest text that reads back as the same value, `3` for 3.0, but
    // writes large and small magnitudes out in full.
    let plain = value.to_string();
    if value == 0.0 || (1e-6..1e16).contains(&value.abs()) {
        return plain;
    }
    let exponent = format!("{value:e}");
    if exponent.len() < plain.len() { exponent } else { plain }
}

/// Whether `text` may be a string cell or a column name.
fn cell_text(text: &str) -> bool {
    !text.chars().any(|c| c.is_control() && c != '\t' && c != '\n')
}

/// A table (module documentation).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Table {
    /// The columns.
    pub columns: Vec<Column>,
    /// The rows, each with one cell per column.
    pub rows: Vec<Vec<Cell>>,
}

/// A table cut to fit a message ([`Table::fit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fitted {
    /// The canonical payload of the rows kept.
    pub payload: String,
    /// The fallback text of the rows kept, with a last line that says how many were left out.
    pub fallback_text: String,
    /// How many rows were left out.
    pub rows_left_out: usize,
}

impl Table {
    /// A table from a `console.table` payload, validated (module documentation); otherwise the
    /// reason, without any of the payload's content.
    pub fn from_payload(payload: &Value) -> Result<Table, String> {
        let object = payload.as_object().ok_or("the payload is not a JSON object")?;
        let columns = object
            .get("columns")
            .and_then(Value::as_array)
            .filter(|columns| (1..=MAX_COLUMNS).contains(&columns.len()))
            .ok_or_else(|| format!("a table has 1 to {MAX_COLUMNS} columns"))?;
        let columns: Vec<Column> = columns
            .iter()
            .enumerate()
            .map(|(n, column)| {
                let name = column
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| name.len() <= MAX_COLUMN_NAME_BYTES && cell_text(name));
                let ty = column.get("type").and_then(Value::as_str).and_then(ColumnType::parse);
                match (name, ty) {
                    (Some(name), Some(ty)) => Ok(Column { name: name.to_owned(), ty }),
                    _ => Err(format!("column {} is not valid", n + 1)),
                }
            })
            .collect::<Result<_, _>>()?;
        let rows = object.get("rows").and_then(Value::as_array).ok_or("a table has rows")?;
        if rows.len() > MAX_ROWS {
            return Err(format!("a table has at most {MAX_ROWS} rows"));
        }
        let mut table = Table { columns, rows: Vec::with_capacity(rows.len()) };
        for (r, row) in rows.iter().enumerate() {
            let row = row
                .as_array()
                .filter(|cells| cells.len() == table.columns.len())
                .ok_or_else(|| format!("row {} does not have one cell per column", r + 1))?;
            let mut cells = Vec::with_capacity(row.len());
            for (column, value) in table.columns.iter().zip(row) {
                let cell = match (column.ty, value) {
                    (_, Value::Null) => Some(Cell::Null),
                    (ColumnType::String, Value::String(text)) if cell_text(text) => {
                        Some(Cell::String(text.clone()))
                    }
                    (ColumnType::Number, Value::Number(number)) => {
                        number.as_f64().filter(|n| n.is_finite()).map(Cell::Number)
                    }
                    (ColumnType::Boolean, Value::Bool(value)) => Some(Cell::Boolean(*value)),
                    _ => None,
                };
                let cell = cell.ok_or_else(|| {
                    format!("row {}, column {}: not a value of its type", r + 1, cells.len() + 1)
                })?;
                cells.push(cell);
            }
            table.rows.push(cells);
        }
        Ok(table)
    }

    /// The canonical payload: compact JSON with the columns, then the rows.
    #[must_use]
    pub fn payload_json(&self) -> String {
        let mut payload = self.payload_head();
        for (n, row) in self.rows.iter().enumerate() {
            if n > 0 {
                payload.push(',');
            }
            payload.push_str(&row_json(row));
        }
        payload.push_str("]}");
        payload
    }

    /// `{"columns":[...],"rows":[`.
    fn payload_head(&self) -> String {
        let columns = serde_json::to_string(&self.columns).unwrap_or_else(|_| "[]".into());
        format!("{{\"columns\":{columns},\"rows\":[")
    }

    /// The header line of the fallback text: the column names, tab-separated.
    fn header_text(&self) -> String {
        let names: Vec<String> =
            self.columns.iter().map(|column| Cell::String(column.name.clone()).text()).collect();
        names.join("\t")
    }

    /// The fallback text: the header line, then one line per row, cells tab-separated (spec
    /// §9.1: used for search and export).
    #[must_use]
    pub fn fallback_text(&self) -> String {
        let mut text = self.header_text();
        for row in &self.rows {
            text.push('\n');
            text.push_str(&row_text(row));
        }
        text
    }

    /// The payload and fallback text of as many leading rows as fit `limit` bytes together,
    /// with a last fallback line that says how many rows were left out (`console show` of a
    /// file larger than a message).
    #[must_use]
    pub fn fit(&self, limit: usize) -> Fitted {
        // Room for the last line ("... 1000000 more rows not shown").
        const NOTE: usize = 48;
        let mut payload = self.payload_head();
        let mut fallback = self.header_text();
        let mut kept = 0;
        for (n, row) in self.rows.iter().enumerate() {
            let json = row_json(row);
            let text = row_text(row);
            let last = n + 1 == self.rows.len();
            let grown = payload.len() + json.len() + 3 + fallback.len() + 1 + text.len();
            if grown + if last { 0 } else { NOTE } > limit {
                break;
            }
            if n > 0 {
                payload.push(',');
            }
            payload.push_str(&json);
            fallback.push('\n');
            fallback.push_str(&text);
            kept += 1;
        }
        payload.push_str("]}");
        let rows_left_out = self.rows.len() - kept;
        if rows_left_out > 0 {
            fallback.push_str(&format!("\n... {rows_left_out} more rows not shown"));
        }
        Fitted { payload, fallback_text: fallback, rows_left_out }
    }
}

fn row_json(row: &[Cell]) -> String {
    serde_json::to_string(row).unwrap_or_else(|_| "[]".into())
}

fn row_text(row: &[Cell]) -> String {
    let cells: Vec<String> = row.iter().map(Cell::text).collect();
    cells.join("\t")
}

/// Why a file is not a table.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// Nothing to read.
    #[error("the input is empty")]
    Empty,
    /// More columns than a table has.
    #[error("the input has more than {MAX_COLUMNS} columns")]
    TooManyColumns,
    /// More rows than a table has.
    #[error("the input has more than {MAX_ROWS} rows")]
    TooManyRows,
    /// JSON that does not parse.
    #[error("the input is not valid JSON")]
    NotJson,
    /// JSON of more values than are read.
    #[error("the input has more than {MAX_JSON_VALUES} JSON values")]
    TooManyValues,
    /// JSON that is no table: not an array of objects, of arrays, or of values, or an object.
    #[error("the JSON is not tabular")]
    NotTabular,
    /// More cells than a table has ([`MAX_CELLS`]).
    #[error("the input has more than {MAX_CELLS} cells")]
    TooManyCells,
}

/// Refuses `rows` rows of `columns` columns when they would make more than [`MAX_CELLS`]
/// cells.
fn check_cells(rows: usize, columns: usize) -> Result<(), ReadError> {
    match rows.checked_mul(columns) {
        Some(cells) if cells <= MAX_CELLS => Ok(()),
        _ => Err(ReadError::TooManyCells),
    }
}

/// The records of delimited text (RFC 4180: fields in double quotes may hold the delimiter,
/// line breaks, and doubled quotes). An unterminated quote runs to the end.
fn records(text: &str, delimiter: char) -> Result<Vec<Vec<String>>, ReadError> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let (mut quoted, mut in_quotes) = (false, false);
    let mut chars = text.chars().peekable();
    // Every field read counts against the cells; the rows' padding is checked by the caller.
    let fields = Counter::new(0usize);
    let end_field = |record: &mut Vec<String>, field: &mut String, quoted: &mut bool| {
        if record.len() >= MAX_COLUMNS {
            return Err(ReadError::TooManyColumns);
        }
        fields.set(fields.get() + 1);
        if fields.get() > MAX_CELLS {
            return Err(ReadError::TooManyCells);
        }
        record.push(std::mem::take(field));
        *quoted = false;
        Ok(())
    };
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() && !quoted => {
                in_quotes = true;
                quoted = true;
            }
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                end_field(&mut record, &mut field, &mut quoted)?;
                let record = std::mem::take(&mut record);
                // A blank line is no record.
                if !(record.len() == 1 && record[0].is_empty()) {
                    if records.len() > MAX_ROWS {
                        return Err(ReadError::TooManyRows);
                    }
                    records.push(record);
                }
            }
            c if c == delimiter => end_field(&mut record, &mut field, &mut quoted)?,
            c => field.push(c),
        }
    }
    if !field.is_empty() || !record.is_empty() || quoted {
        end_field(&mut record, &mut field, &mut quoted)?;
        if records.len() > MAX_ROWS {
            return Err(ReadError::TooManyRows);
        }
        records.push(record);
    }
    Ok(records)
}

/// Whether `text` is a number as JSON writes one (no leading zeros, no `+`, no `inf`), and its
/// value when it is finite.
fn json_number(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    let mut i = usize::from(bytes.first() == Some(&b'-'));
    let digits = |i: &mut usize| {
        let start = *i;
        while bytes.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i - start
    };
    let integer_start = i;
    let integer = digits(&mut i);
    if integer == 0 || (integer > 1 && bytes[integer_start] == b'0') {
        return None;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        if digits(&mut i) == 0 {
            return None;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return None;
        }
    }
    if i != bytes.len() {
        return None;
    }
    text.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// The type all the non-empty cells of a column share.
fn infer(cells: impl Iterator<Item = Option<Infer>> + Clone) -> ColumnType {
    let present = || cells.clone().flatten();
    if present().next().is_none() {
        ColumnType::String
    } else if present().all(|cell| matches!(cell, Infer::Number(_))) {
        ColumnType::Number
    } else if present().all(|cell| matches!(cell, Infer::Boolean(_))) {
        ColumnType::Boolean
    } else {
        ColumnType::String
    }
}

/// A value read, before its column's type is known.
#[derive(Debug, Clone, PartialEq)]
enum Infer {
    Number(f64),
    Boolean(bool),
    Text(String),
}

impl Infer {
    fn of_text(text: &str) -> Option<Infer> {
        if text.is_empty() {
            None
        } else if let Some(number) = json_number(text) {
            Some(Infer::Number(number))
        } else {
            match text {
                "true" => Some(Infer::Boolean(true)),
                "false" => Some(Infer::Boolean(false)),
                _ => Some(Infer::Text(text.to_owned())),
            }
        }
    }

    fn into_cell(self, ty: ColumnType) -> Cell {
        match (ty, self) {
            (ColumnType::Number, Infer::Number(n)) => Cell::Number(n),
            (ColumnType::Boolean, Infer::Boolean(b)) => Cell::Boolean(b),
            (_, Infer::Number(n)) => Cell::String(number_text(n)),
            (_, Infer::Boolean(b)) => Cell::String(b.to_string()),
            (_, Infer::Text(text)) => Cell::String(text),
        }
    }
}

/// A table of columns named `names` and rows of values, each column of the type its values
/// share. Names and texts lose control characters but tab and line feed.
fn build(names: Vec<String>, rows: Vec<Vec<Option<Infer>>>) -> Table {
    let clean = |text: String| -> String {
        if cell_text(&text) {
            text
        } else {
            text.chars().filter(|c| !c.is_control() || *c == '\t' || *c == '\n').collect()
        }
    };
    let width = names.len();
    let types: Vec<ColumnType> = (0..width)
        .map(|c| infer(rows.iter().map(move |row| row.get(c).cloned().flatten())))
        .collect();
    let columns = names
        .into_iter()
        .zip(&types)
        .map(|(name, ty)| {
            let mut name = clean(name);
            if name.len() > MAX_COLUMN_NAME_BYTES {
                let mut cut = MAX_COLUMN_NAME_BYTES;
                while !name.is_char_boundary(cut) {
                    cut -= 1;
                }
                name.truncate(cut);
            }
            Column { name, ty: *ty }
        })
        .collect();
    let rows = rows
        .into_iter()
        .map(|row| {
            let mut row: Vec<Cell> = row
                .into_iter()
                .zip(&types)
                .map(|(cell, ty)| match cell {
                    None => Cell::Null,
                    Some(value) => match value.into_cell(*ty) {
                        Cell::String(text) => Cell::String(clean(text)),
                        cell => cell,
                    },
                })
                .collect();
            row.resize(width, Cell::Null);
            row
        })
        .collect();
    Table { columns, rows }
}

/// A table from delimited text (CSV with `,`, TSV with a tab): the first record names the
/// columns (an empty name becomes `column N`), short records get empty cells, long ones add
/// columns. A byte order mark is skipped.
pub fn read_delimited(text: &str, delimiter: char) -> Result<Table, ReadError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut records = records(text, delimiter)?.into_iter();
    let mut names = records.next().ok_or(ReadError::Empty)?;
    let rows: Vec<Vec<Option<Infer>>> =
        records.map(|record| record.iter().map(|field| Infer::of_text(field)).collect()).collect();
    let width = rows.iter().map(Vec::len).max().unwrap_or(0).max(names.len());
    if width > MAX_COLUMNS {
        return Err(ReadError::TooManyColumns);
    }
    check_cells(rows.len(), width)?;
    names.resize(width, String::new());
    for (n, name) in names.iter_mut().enumerate() {
        if name.is_empty() {
            *name = format!("column {}", n + 1);
        }
    }
    Ok(build(names, rows))
}

/// A JSON value with its objects' keys in the order they were written.
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Integer(i64),
    Unsigned(u64),
    Float(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// `text` as JSON, at most [`MAX_JSON_VALUES`] values of it.
fn parse_json(text: &str) -> Result<Json, ReadError> {
    let left = Counter::new(MAX_JSON_VALUES);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = JsonSeed { left: &left }.deserialize(&mut deserializer);
    match value.and_then(|value| deserializer.end().map(|()| value)) {
        Ok(value) => Ok(value),
        Err(_) if left.get() == 0 => Err(ReadError::TooManyValues),
        Err(_) => Err(ReadError::NotJson),
    }
}

/// Reads one JSON value, counting it against the values left.
#[derive(Clone, Copy)]
struct JsonSeed<'a> {
    left: &'a Counter<usize>,
}

impl<'de> DeserializeSeed<'de> for JsonSeed<'_> {
    type Value = Json;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Json, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl JsonSeed<'_> {
    /// Counts one value; an error once none is left.
    fn take<E: de::Error>(self) -> Result<(), E> {
        match self.left.get().checked_sub(1) {
            Some(left) => {
                self.left.set(left);
                Ok(())
            }
            None => Err(E::custom("too many values")),
        }
    }
}

impl<'de> Visitor<'de> for JsonSeed<'_> {
    type Value = Json;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Json, E> {
        self.take()?;
        Ok(Json::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Json, E> {
        self.take()?;
        Ok(Json::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Json, E> {
        self.take()?;
        Ok(Json::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Json, E> {
        self.take()?;
        Ok(Json::Integer(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Json, E> {
        self.take()?;
        Ok(Json::Unsigned(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Json, E> {
        self.take()?;
        Ok(Json::Float(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Json, E> {
        self.take()?;
        Ok(Json::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Json, E> {
        self.take()?;
        Ok(Json::String(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
        self.take()?;
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(self)? {
            items.push(item);
        }
        // A container is held as long as the document is: no unused room.
        items.shrink_to_fit();
        Ok(Json::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
        self.take()?;
        let mut entries: Vec<(String, Json)> = Vec::new();
        // The places of the keys, kept only for an object of more than [`SCANNED_KEYS`] of
        // them: a small object is searched, so that a document of millions of them holds no
        // table per object.
        let mut places: Option<HashMap<String, usize>> = None;
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(self)?;
            // A repeated key keeps its first place and its last value, as JSON readers do.
            let place = match &places {
                Some(places) => places.get(&key).copied(),
                None => entries.iter().position(|(held, _)| *held == key),
            };
            match place.and_then(|place| entries.get_mut(place)) {
                Some(entry) => entry.1 = value,
                None => {
                    if let Some(places) = places.as_mut() {
                        places.insert(key.clone(), entries.len());
                    }
                    entries.push((key, value));
                    if places.is_none() && entries.len() > SCANNED_KEYS {
                        places = Some(
                            entries
                                .iter()
                                .enumerate()
                                .map(|(n, (key, _))| (key.clone(), n))
                                .collect(),
                        );
                    }
                }
            }
        }
        entries.shrink_to_fit();
        Ok(Json::Object(entries))
    }
}

/// Most keys of an object that are found by searching them in order, before the object gets a
/// table of their places.
const SCANNED_KEYS: usize = 16;

impl Serialize for Json {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Json::Null => serializer.serialize_unit(),
            Json::Bool(value) => serializer.serialize_bool(*value),
            Json::Integer(value) => serializer.serialize_i64(*value),
            Json::Unsigned(value) => serializer.serialize_u64(*value),
            Json::Float(value) => serializer.serialize_f64(*value),
            Json::String(value) => serializer.serialize_str(value),
            Json::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Json::Object(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

impl Json {
    /// The value as a cell before its column's type is known: nested arrays and objects as
    /// their JSON text.
    #[allow(clippy::cast_precision_loss, reason = "a table shows numbers as doubles")]
    fn cell(&self) -> Option<Infer> {
        match self {
            Json::Null => None,
            Json::Bool(value) => Some(Infer::Boolean(*value)),
            Json::Integer(value) => Some(Infer::Number(*value as f64)),
            Json::Unsigned(value) => Some(Infer::Number(*value as f64)),
            Json::Float(value) => Some(Infer::Number(*value)),
            Json::String(value) => Some(Infer::Text(value.clone())),
            nested => Some(Infer::Text(serde_json::to_string(nested).unwrap_or_default())),
        }
    }
}

/// A table from JSON (`console show data.json`): an array of objects (one column per key, in
/// the order the keys first appear), of arrays (columns `1`, `2`, ...), or of values (one column
/// `value`); or an object (columns `key` and `value`). Nested values are shown as their JSON.
pub fn read_json(text: &str) -> Result<Table, ReadError> {
    let value = parse_json(text)?;
    match value {
        Json::Array(items) if items.is_empty() => Err(ReadError::Empty),
        Json::Array(items) if items.len() > MAX_ROWS => Err(ReadError::TooManyRows),
        Json::Array(items) if items.iter().all(|i| matches!(i, Json::Object(_))) => {
            let mut names: Vec<String> = Vec::new();
            let mut columns: HashMap<&str, usize> = HashMap::new();
            for item in &items {
                if let Json::Object(entries) = item {
                    for (key, _) in entries {
                        if !columns.contains_key(key.as_str()) {
                            if names.len() >= MAX_COLUMNS {
                                return Err(ReadError::TooManyColumns);
                            }
                            columns.insert(key.as_str(), names.len());
                            names.push(key.clone());
                        }
                    }
                }
            }
            check_cells(items.len(), names.len())?;
            let rows = items
                .iter()
                .map(|item| {
                    let mut cells: Vec<Option<Infer>> = vec![None; names.len()];
                    if let Json::Object(entries) = item {
                        for (key, value) in entries {
                            if let Some(cell) =
                                columns.get(key.as_str()).and_then(|at| cells.get_mut(*at))
                            {
                                *cell = value.cell();
                            }
                        }
                    }
                    cells
                })
                .collect();
            Ok(build(names, rows))
        }
        Json::Array(items) if items.iter().all(|i| matches!(i, Json::Array(_))) => {
            let width = items
                .iter()
                .map(|item| if let Json::Array(cells) = item { cells.len() } else { 0 })
                .max()
                .unwrap_or(0);
            if width == 0 {
                return Err(ReadError::NotTabular);
            }
            if width > MAX_COLUMNS {
                return Err(ReadError::TooManyColumns);
            }
            check_cells(items.len(), width)?;
            let names = (1..=width).map(|n| n.to_string()).collect();
            let rows = items
                .iter()
                .map(|item| match item {
                    Json::Array(cells) => cells.iter().map(Json::cell).collect(),
                    _ => Vec::new(),
                })
                .collect();
            Ok(build(names, rows))
        }
        Json::Array(items)
            if items.iter().all(|i| !matches!(i, Json::Array(_) | Json::Object(_))) =>
        {
            check_cells(items.len(), 1)?;
            let rows = items.iter().map(|item| vec![item.cell()]).collect();
            Ok(build(vec!["value".into()], rows))
        }
        Json::Object(entries) if entries.is_empty() => Err(ReadError::Empty),
        Json::Object(entries) if entries.len() > MAX_ROWS => Err(ReadError::TooManyRows),
        Json::Object(entries) => {
            check_cells(entries.len(), 2)?;
            let rows = entries
                .iter()
                .map(|(key, value)| vec![Some(Infer::Text(key.clone())), value.cell()])
                .collect();
            Ok(build(vec!["key".into(), "value".into()], rows))
        }
        _ => Err(ReadError::NotTabular),
    }
}

/// `text` (JSON) pretty-printed with its keys in their order, for JSON that is no table.
pub fn pretty_json(text: &str) -> Result<String, ReadError> {
    let value = parse_json(text)?;
    serde_json::to_string_pretty(&value).map_err(|_| ReadError::NotJson)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    #[test]
    fn the_spec_example_is_a_valid_table() {
        let payload = json!({
            "columns": [{"name": "name", "type": "string"}, {"name": "duration_ms", "type": "number"}],
            "rows": [["parse", 12.4], ["render", 8.1]]
        });
        let table = Table::from_payload(&payload).unwrap();
        assert_eq!(table.rows.len(), 2);
        assert_eq!(
            table.payload_json(),
            r#"{"columns":[{"name":"name","type":"string"},{"name":"duration_ms","type":"number"}],"rows":[["parse",12.4],["render",8.1]]}"#
        );
        assert_eq!(table.fallback_text(), "name\tduration_ms\nparse\t12.4\nrender\t8.1");
        assert_eq!(
            Table::from_payload(&serde_json::from_str(&table.payload_json()).unwrap()),
            Ok(table)
        );
    }

    #[test]
    fn invalid_tables_are_refused() {
        let columns = json!([{"name": "n", "type": "number"}]);
        for payload in [
            json!({"columns": [], "rows": []}),
            json!({"columns": [{"name": "n", "type": "date"}], "rows": []}),
            json!({"columns": [{"name": "\u{1b}", "type": "string"}], "rows": []}),
            json!({"columns": columns, "rows": [["x"]]}),
            json!({"columns": columns, "rows": [[1, 2]]}),
            json!({"columns": columns, "rows": [1]}),
            json!({"columns": columns}),
            json!([1]),
        ] {
            assert!(Table::from_payload(&payload).is_err(), "{payload}");
        }
        let nulls = json!({"columns": columns, "rows": [[null], [3]]});
        assert!(Table::from_payload(&nulls).is_ok());
    }

    #[test]
    fn whole_numbers_are_written_without_a_fraction() {
        let payload = json!({"columns": [{"name": "n", "type": "number"}], "rows": [[1], [12.0], [-3], [0.5]]});
        let table = Table::from_payload(&payload).unwrap();
        assert_eq!(
            table.payload_json(),
            r#"{"columns":[{"name":"n","type":"number"}],"rows":[[1],[12],[-3],[0.5]]}"#
        );
        // A table of whole numbers is no larger in its canonical form than as submitted.
        let text = format!(
            r#"{{"columns":[{{"name":"n","type":"number"}}],"rows":[{}]}}"#,
            vec!["[7]"; 1000].join(",")
        );
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(Table::from_payload(&value).unwrap().payload_json(), text);
    }

    /// The canonical text of the one number cell `submitted` (JSON number text).
    fn canonical_number(submitted: &str) -> String {
        let text =
            format!(r#"{{"columns":[{{"name":"n","type":"number"}}],"rows":[[{submitted}]]}}"#);
        let value: Value = serde_json::from_str(&text).unwrap();
        let payload = Table::from_payload(&value).unwrap().payload_json();
        let cell = payload.strip_prefix(r#"{"columns":[{"name":"n","type":"number"}],"rows":[["#);
        cell.and_then(|cell| cell.strip_suffix("]]}")).unwrap().to_owned()
    }

    #[test]
    fn numbers_in_exponent_form_do_not_grow() {
        for (submitted, canonical) in [
            ("1e15", "1e15"),
            ("1E+15", "1e15"),
            ("1e300", "1e300"),
            ("1.5e300", "1.5e300"),
            ("1e-7", "1e-7"),
            ("-2e15", "-2e15"),
            ("1e3", "1e3"),
            ("1000", "1e3"),
            ("100", "100"),
            ("12.4", "12.4"),
            ("0.25", "0.25"),
            ("1e0", "1"),
            ("123456789012345678", "123456789012345680"),
        ] {
            assert_eq!(canonical_number(submitted), canonical, "{submitted}");
        }
        // A table of 1e15s is not larger in its canonical form than as submitted.
        let text = format!(
            r#"{{"columns":[{{"name":"n","type":"number"}}],"rows":[{}]}}"#,
            vec!["[1e15]"; 1000].join(",")
        );
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(Table::from_payload(&value).unwrap().payload_json(), text);
    }

    #[test]
    fn json_of_too_many_values_is_refused_and_objects_are_read_in_linear_time() {
        let many = format!("[{}]", vec!["[]"; MAX_JSON_VALUES].join(","));
        assert_eq!(read_json(&many), Err(ReadError::TooManyValues));
        assert_eq!(pretty_json(&many), Err(ReadError::TooManyValues));
        // An object of many keys; a repeated key keeps its first place and its last value.
        let keys: Vec<String> = (0..50_000).map(|n| format!(r#""k{n}":{n}"#)).collect();
        let object = format!(r#"{{{},"k0":"last"}}"#, keys.join(","));
        let table = read_json(&object).unwrap();
        assert_eq!(table.rows.len(), 50_000);
        assert_eq!(table.rows[0], [Cell::String("k0".into()), Cell::String("last".into())]);
        // Many rows of many columns.
        let names: Vec<String> = (0..MAX_COLUMNS).map(|n| format!(r#""c{n}":{n}"#)).collect();
        let row = format!("{{{}}}", names.join(","));
        let rows = format!("[{}]", vec![row.as_str(); 200].join(","));
        let table = read_json(&rows).unwrap();
        assert_eq!((table.columns.len(), table.rows.len()), (MAX_COLUMNS, 200));
        assert_eq!(table.rows[199][MAX_COLUMNS - 1], Cell::Number(1023.0));
    }

    /// Rows × columns are capped before any row is made: a short input that names many columns
    /// once and then has many empty rows is refused by every reader, not padded.
    #[test]
    fn short_inputs_of_many_wide_empty_rows_are_refused() {
        let rows = MAX_CELLS / MAX_COLUMNS + 1;
        let names: Vec<String> = (0..MAX_COLUMNS).map(|n| format!(r#""c{n}":0"#)).collect();
        let objects = format!("[{{{}}}{}]", names.join(","), ",{}".repeat(rows));
        assert!(objects.len() < 20_000);
        assert_eq!(read_json(&objects), Err(ReadError::TooManyCells));
        let first = format!("[{}]", vec!["0"; MAX_COLUMNS].join(","));
        let arrays = format!("[{first}{}]", ",[]".repeat(rows));
        assert_eq!(read_json(&arrays), Err(ReadError::TooManyCells));
        let header = vec!["c"; MAX_COLUMNS].join(",");
        let csv = format!("{header}{}", "\nx".repeat(rows));
        assert_eq!(read_delimited(&csv, ','), Err(ReadError::TooManyCells));
        // Fields alone count too.
        let fields = "a\n".repeat(MAX_CELLS + 1);
        assert_eq!(read_delimited(&fields, ','), Err(ReadError::TooManyCells));
        // Up to the cap, they are read.
        let at_cap =
            format!("[{{{}}}{}]", names.join(","), ",{}".repeat(MAX_CELLS / MAX_COLUMNS - 1));
        assert_eq!(read_json(&at_cap).map(|t| t.rows.len()), Ok(MAX_CELLS / MAX_COLUMNS));
    }

    #[test]
    fn numbers_are_shown_never_longer_than_their_exponent_form() {
        assert_eq!(Cell::Number(1e300).text(), "1e300");
        assert_eq!(Cell::Number(1e-7).text(), "1e-7");
        assert_eq!(Cell::Number(12.4).text(), "12.4");
        assert_eq!(Cell::Number(3.0).text(), "3");
        assert_eq!(Cell::Number(-300.0).text(), "-300");
        assert_eq!(Cell::Number(1000.0).text(), "1000");
        assert_eq!(Cell::Number(1.5e-7).text(), "1.5e-7");
    }

    #[test]
    fn csv_is_read_with_quotes_types_and_ragged_rows() {
        let csv = "\u{feff}name,ms,ok,zip\r\nparse,12.4,true,007\n\"a, \"\"b\"\"\nc\",-3e2,false,\nlast,,true\n\n";
        let table = read_delimited(csv, ',').unwrap();
        let types: Vec<ColumnType> = table.columns.iter().map(|c| c.ty).collect();
        assert_eq!(
            types,
            [ColumnType::String, ColumnType::Number, ColumnType::Boolean, ColumnType::String]
        );
        assert_eq!(table.rows.len(), 3);
        assert_eq!(table.rows[1][0], Cell::String("a, \"b\"\nc".into()));
        assert_eq!(table.rows[1][1], Cell::Number(-300.0));
        assert_eq!(table.rows[0][3], Cell::String("007".into()), "a leading zero is text");
        assert_eq!(
            table.rows[2],
            [Cell::String("last".into()), Cell::Null, Cell::Boolean(true), Cell::Null]
        );
        let long = read_delimited("a\n1,2,3\n", ',').unwrap();
        let names: Vec<&str> = long.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "column 2", "column 3"]);
        let tsv = read_delimited("x\ty\n1\t2\n", '\t').unwrap();
        assert_eq!(tsv.rows[0], [Cell::Number(1.0), Cell::Number(2.0)]);
        assert_eq!(read_delimited("", ','), Err(ReadError::Empty));
        assert!(Table::from_payload(&serde_json::from_str(&table.payload_json()).unwrap()).is_ok());
    }

    #[test]
    fn json_is_read_as_a_table_in_key_order() {
        let table = read_json(r#"[{"z": 1, "a": "x"}, {"a": "y", "n": {"k": [1]}}]"#).unwrap();
        let names: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["z", "a", "n"]);
        assert_eq!(table.rows[1][2], Cell::String(r#"{"k":[1]}"#.into()));
        let arrays = read_json("[[1, 2], [3]]").unwrap();
        assert_eq!(arrays.rows[1], [Cell::Number(3.0), Cell::Null]);
        let values = read_json(r#"[1, "a", true]"#).unwrap();
        assert_eq!(values.columns[0].ty, ColumnType::String);
        let object = read_json(r#"{"b": 2, "a": 1}"#).unwrap();
        assert_eq!(object.rows[0][0], Cell::String("b".into()));
        assert_eq!(read_json("3"), Err(ReadError::NotTabular));
        assert_eq!(read_json("[1,"), Err(ReadError::NotJson));
        assert_eq!(read_json("[]"), Err(ReadError::Empty));
        assert!(pretty_json(r#"{"b":{"a":1}}"#).unwrap().contains("\"b\""));
    }

    #[test]
    fn a_large_table_is_cut_to_fit_and_says_so() {
        let rows =
            (0..10_000).map(|n| vec![Cell::Number(f64::from(n)), Cell::String("x".repeat(40))]);
        let table = Table {
            columns: vec![
                Column { name: "n".into(), ty: ColumnType::Number },
                Column { name: "s".into(), ty: ColumnType::String },
            ],
            rows: rows.collect(),
        };
        let fitted = table.fit(100_000);
        assert!(fitted.payload.len() + fitted.fallback_text.len() <= 100_000);
        assert!(fitted.rows_left_out > 0);
        assert!(
            fitted
                .fallback_text
                .ends_with(&format!("{} more rows not shown", fitted.rows_left_out))
        );
        let back = Table::from_payload(&serde_json::from_str(&fitted.payload).unwrap()).unwrap();
        assert_eq!(back.rows.len() + fitted.rows_left_out, 10_000);
        let all = table.fit(usize::MAX);
        assert_eq!((all.rows_left_out, all.payload), (0, table.payload_json()));
    }

    proptest! {
        #[test]
        fn readers_never_panic(text in "[a-z0-9,\t\"\r\n.e+-]{0,200}") {
            for delimiter in [',', '\t'] {
                if let Ok(table) = read_delimited(&text, delimiter) {
                    let payload: Value = serde_json::from_str(&table.payload_json()).unwrap();
                    prop_assert_eq!(Table::from_payload(&payload), Ok(table));
                }
            }
            let _ = read_json(&text);
        }

        #[test]
        fn json_readers_never_panic(text in r#"[\[\]\{\}",:0-9a-z \\]{0,200}"#) {
            if let Ok(table) = read_json(&text) {
                let payload: Value = serde_json::from_str(&table.payload_json()).unwrap();
                prop_assert!(Table::from_payload(&payload).is_ok());
            }
            let _ = pretty_json(&text);
        }

        /// A number never takes more bytes in the canonical payload than the producer wrote,
        /// and keeps its value.
        #[test]
        fn a_number_is_never_longer_canonical_than_submitted(
            text in "-?[0-9]{1,18}(\\.[0-9]{1,17})?([eE][+-]?[0-9]{1,3})?"
        ) {
            let Some(value) = serde_json::from_str::<f64>(&text).ok().filter(|n| n.is_finite())
            else {
                return Ok(());
            };
            // A leading zero is no JSON.
            prop_assume!(serde_json::from_str::<Value>(&text).is_ok());
            let canonical = canonical_number(&text);
            // A producer's own `1001E7` has no shorter form than `1.001e10`: two bytes at most.
            prop_assert!(canonical.len() <= text.len() + 2, "{} -> {}", text, canonical);
            prop_assert_eq!(serde_json::from_str::<f64>(&canonical).unwrap(), value);
            // A second pass changes nothing.
            prop_assert_eq!(canonical_number(&canonical), canonical);
        }

        #[test]
        fn numbers_are_read_as_json_writes_them(text in "-?[0-9]{1,5}(\\.[0-9]{1,3})?([eE][+-]?[0-9]{1,2})?") {
            let expected = serde_json::from_str::<f64>(&text).ok().filter(|n| n.is_finite());
            let read = json_number(&text);
            prop_assert_eq!(read.is_some(), expected.is_some());
            if let (Some(read), Some(expected)) = (read, expected) {
                prop_assert!((read - expected).abs() <= expected.abs() * 1e-12);
            }
        }
    }
}
