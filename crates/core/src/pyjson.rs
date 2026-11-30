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
//! Floats are written as Python's `repr` writes them ([`float_repr`]).
//!
//! Also here, for messages and values that must read as Python's do:
//! [`format_g`] (`f"{x:g}"`), [`round_ndigits`] (`round(x, n)`) and [`repr`]
//! (`repr()` of a JSON value).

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

/// Python's `repr(float)`: the shortest round-tripping digits, in fixed
/// notation for decimal exponents -4..16 and scientific otherwise.
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.into();
    }
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').expect("{:e} has an exponent");
    let exp: i32 = exp.parse().expect("integer exponent");
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => ("-", m),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            let e = exp as usize;
            let (int, frac) = if digits.len() > e + 1 {
                (digits[..=e].to_owned(), digits[e + 1..].to_owned())
            } else {
                (
                    format!("{digits}{}", "0".repeat(e + 1 - digits.len())),
                    "0".to_owned(),
                )
            };
            format!("{sign}{int}.{frac}")
        } else {
            let zeros = "0".repeat((-exp - 1) as usize);
            format!("{sign}0.{zeros}{digits}")
        }
    } else {
        let rest = if digits.len() > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{}{rest}e{esign}{:02}", &digits[..1], exp.abs())
    }
}

/// `f"{x:g}"`: six significant digits, fixed notation for decimal exponents
/// -4..6 and scientific otherwise, trailing zeros removed.
pub fn format_g(x: f64) -> String {
    format_g_precision(x, 6)
}

/// `f"{x:.{precision}g}"`: `precision` significant digits (at least 1), fixed
/// notation for decimal exponents -4..precision and scientific otherwise,
/// trailing zeros removed.
pub fn format_g_precision(x: f64, precision: usize) -> String {
    let p = precision.max(1);
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.into();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let strip = |s: &str| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s.to_owned()
        }
    };
    let sci = format!("{x:.*e}", p - 1);
    let (mantissa, exp) = sci.split_once('e').expect("{:e} has an exponent");
    let exp: i32 = exp.parse().expect("integer exponent");
    if exp >= -4 && exp < p as i32 {
        strip(&format!("{x:.*}", (p as i32 - 1 - exp) as usize))
    } else {
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{}e{esign}{:02}", strip(mantissa), exp.abs())
    }
}

/// `round(x, ndigits)`: the nearest value with `ndigits` decimals, ties
/// (on the exact binary value) to even, as Python rounds.
pub fn round_ndigits(x: f64, ndigits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.ndigits$}").parse().unwrap_or(x)
}

/// Python's `repr()` of the value a JSON document decodes to: `None`,
/// `True`, `'text'`, `[1, 2.0]`, `{'k': 'v'}`.
pub fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.is_f64() => float_repr(n.as_f64().unwrap_or(f64::NAN)),
        Value::Number(n) => n.to_string(),
        Value::String(s) => str_repr(s),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", str_repr(k), repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// `repr(str)`: single quotes unless the text holds one and no double quote.
pub fn str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

struct Compact;

impl Formatter for Compact {
    fn write_f64<W: ?Sized + Write>(&mut self, w: &mut W, value: f64) -> io::Result<()> {
        w.write_all(float_repr(value).as_bytes())
    }
    fn write_f32<W: ?Sized + Write>(&mut self, w: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(w, f64::from(value))
    }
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
    fn write_f64<W: ?Sized + Write>(&mut self, w: &mut W, value: f64) -> io::Result<()> {
        w.write_all(float_repr(value).as_bytes())
    }
    fn write_f32<W: ?Sized + Write>(&mut self, w: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(w, f64::from(value))
    }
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

    #[test]
    fn floats_follow_python_repr() {
        for (f, s) in [
            (22.0, "22.0"),
            (14.58, "14.58"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e-5, "1.5e-05"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.2345e20, "1.2345e+20"),
            (-2.5, "-2.5"),
            (0.0, "0.0"),
            (123456.789, "123456.789"),
        ] {
            assert_eq!(float_repr(f), s, "{f}");
        }
    }

    #[test]
    fn format_g_matches_python() {
        // python3 -c 'print([f"{x:g}" for x in ...])'
        for (f, s) in [
            (40.0, "40"),
            (99.9, "99.9"),
            (99.91, "99.91"),
            (1000.0, "1000"),
            (-85.0, "-85"),
            (0.0, "0"),
            (123456.0, "123456"),
            (1234567.0, "1.23457e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (f64::INFINITY, "inf"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(format_g(f), s, "{f}");
        }
    }

    #[test]
    fn round_ndigits_matches_python() {
        // round(0.25, 1) == 0.2 (a true tie, to even); 0.35 is 0.34999...
        for (x, n, want) in [
            (0.25, 1, 0.2),
            (0.35, 1, 0.3),
            (0.05, 1, 0.1),
            (14.25, 1, 14.2),
            (2.675, 2, 2.67),
            (4000.0, 1, 4000.0),
            (14.285714285714286, 1, 14.3),
        ] {
            assert_eq!(round_ndigits(x, n), want, "round({x}, {n})");
        }
    }

    #[test]
    fn repr_matches_python() {
        let v = json!([null, true, 1, 2.5, "a'b", "x", {"k": []}]);
        assert_eq!(repr(&v), r#"[None, True, 1, 2.5, "a'b", 'x', {'k': []}]"#);
        assert_eq!(str_repr("a\nb\\"), r"'a\nb\\'");
        assert_eq!(str_repr("both'\""), r#"'both\'"'"#);
    }
}
