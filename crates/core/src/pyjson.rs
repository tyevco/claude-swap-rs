//! JSON text byte-for-byte as Python's `json.dumps` writes it.
//!
//! Python cswap and this port share one store, and some of what they write is
//! compared as text: a composed credential is written to a slot and later
//! compared against the live one. Matching `json.dumps` keeps those
//! comparisons stable whichever version wrote the bytes:
//!
//! - [`dumps`]: `json.dumps(v)`, separators `", "` and `": "`;
//! - [`dumps_indent2`]: `json.dumps(v, indent=2)`, no trailing newline.
//!
//! Both escape every character outside printable ASCII as `\uXXXX` (UTF-16,
//! surrogate pairs above the BMP), as `ensure_ascii=True` does. Key order is
//! the map's (serde_json's `preserve_order`), as a Python dict keeps it.
//! Floats are formatted by serde_json, which can differ from Python's `repr`
//! in exponent spelling; nothing cswap writes holds one.

use std::io::{self, Write};

use serde::Serialize;
use serde_json::Value;
use serde_json::ser::{Formatter, PrettyFormatter};

/// Write a string fragment with every non-printable-ASCII character escaped.
/// serde_json has already escaped `"`, `\` and control characters.
fn write_ascii_fragment<W: ?Sized + Write>(writer: &mut W, fragment: &str) -> io::Result<()> {
    let mut start = 0;
    for (i, c) in fragment.char_indices() {
        if (' '..='~').contains(&c) {
            continue;
        }
        writer.write_all(&fragment.as_bytes()[start..i])?;
        let mut units = [0u16; 2];
        for unit in c.encode_utf16(&mut units) {
            write!(writer, "\\u{unit:04x}")?;
        }
        start = i + c.len_utf8();
    }
    writer.write_all(&fragment.as_bytes()[start..])
}

struct Compact;

impl Formatter for Compact {
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
    fn write_string_fragment<W: ?Sized + Write>(&mut self, w: &mut W, f: &str) -> io::Result<()> {
        write_ascii_fragment(w, f)
    }
}

struct Pretty(PrettyFormatter<'static>);

impl Formatter for Pretty {
    fn begin_array<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_array(w)
    }
    fn end_array<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array(w)
    }
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_array_value(w, first)
    }
    fn end_array_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array_value(w)
    }
    fn begin_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object(w)
    }
    fn end_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object(w)
    }
    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_object_key(w, first)
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object_value(w)
    }
    fn end_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_value(w)
    }
    fn write_string_fragment<W: ?Sized + Write>(&mut self, w: &mut W, f: &str) -> io::Result<()> {
        write_ascii_fragment(w, f)
    }
}

fn render(value: &Value, formatter: impl Formatter) -> String {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, formatter);
    value
        .serialize(&mut ser)
        .expect("serialising a Value to memory cannot fail");
    String::from_utf8(out).expect("ASCII output")
}

/// `json.dumps(value)`.
pub fn dumps(value: &Value) -> String {
    render(value, Compact)
}

/// `json.dumps(value, indent=2)`.
pub fn dumps_indent2(value: &Value) -> String {
    render(value, Pretty(PrettyFormatter::with_indent(b"  ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compact_matches_python_json_dumps() {
        let v = json!({"a": [1, {"b": "é\u{7f}\u{1F600}"}], "c": {}});
        // python3 -c 'import json; print(json.dumps(...))'
        assert_eq!(
            dumps(&v),
            r#"{"a": [1, {"b": "\u00e9\u007f\ud83d\ude00"}], "c": {}}"#
        );
    }

    #[test]
    fn indent2_matches_python_json_dumps() {
        let v = json!({"a": [1, {}], "e": [], "q": "x\"\n"});
        assert_eq!(
            dumps_indent2(&v),
            "{\n  \"a\": [\n    1,\n    {}\n  ],\n  \"e\": [],\n  \"q\": \"x\\\"\\n\"\n}"
        );
    }

    #[test]
    fn key_order_is_kept() {
        let v: Value = serde_json::from_str(r#"{"z": 1, "a": 2}"#).unwrap();
        assert_eq!(dumps(&v), r#"{"z": 1, "a": 2}"#);
    }
}
