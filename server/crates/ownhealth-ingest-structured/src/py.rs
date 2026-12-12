//! The bits of Python's behaviour the importers depend on: truthiness and `str()` of JSON values,
//! `repr(float)`, `Decimal(str(v))`, `round()`, `json.dumps(sort_keys=True)`, `datetime.fromisoformat`
//! and `splitlines`, so the Rust importers read a file exactly as the Python ones did.

pub use ownhealth_normalize::sent::{dec, float_repr, get_truthy, list, obj, py_str, s, truthy};
use serde_json::Value;

/// `format(Decimal(str(v)), "f")` for an int or float, `str(v)` for anything else (`_num_text`).
pub fn num_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) if n.is_f64() => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            // Rust prints the shortest digits in fixed notation; Python keeps a ".0" on integral floats
            // below 1e16 (`Decimal("100.0")`), and expands exponents (`Decimal("1e-05")` -> 0.00001).
            if f.fract() == 0.0 && f.abs() < 1e16 {
                format!("{f:.1}")
            } else {
                format!("{f}")
            }
        }
        other => py_str(other),
    }
}

/// Python's `round(x, n)`: correctly rounded, ties to even on the exact binary value.
pub fn round(x: f64, n: usize) -> f64 {
    format!("{x:.n$}").parse().unwrap_or(x)
}

/// `json.dumps(v, sort_keys=True)`: `", "` and `": "` separators, ASCII only.
pub fn dumps_sorted(v: &Value) -> String {
    let mut out = String::new();
    dump(v, true, &mut out);
    out
}

/// `json.dumps(v)`: keys in insertion order.
pub fn dumps(v: &Value) -> String {
    let mut out = String::new();
    dump(v, false, &mut out);
    out
}

fn dump(v: &Value, sort: bool, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if n.is_f64() {
                let f = n.as_f64().unwrap_or(f64::NAN);
                out.push_str(&match f {
                    f if f.is_nan() => "NaN".to_string(),
                    f if f.is_infinite() && f > 0.0 => "Infinity".to_string(),
                    f if f.is_infinite() => "-Infinity".to_string(),
                    f => float_repr(f),
                });
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => ascii_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump(item, sort, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            if sort {
                keys.sort();
            }
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                ascii_str(k, out);
                out.push_str(": ");
                dump(&map[k.as_str()], sort, out);
            }
            out.push('}');
        }
    }
}

fn ascii_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `bytes.splitlines()` / `str.splitlines()` for `\n`, `\r\n` and `\r`.
pub fn splitlines(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'\n' => {
                out.push(&data[start..i]);
                start = i + 1;
            }
            b'\r' => {
                out.push(&data[start..i]);
                if data.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

/// `date.fromisoformat` and `datetime.fromisoformat` of an aware datetime live with the FHIR time
/// reader, which the store shares.
pub use ownhealth_core::fhir::time::{fromisoformat_aware, fromisoformat_date};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn floats_print_like_python() {
        for (f, want) in [
            (5.9, "5.9"),
            (100.0, "100.0"),
            (1e-05, "1e-05"),
            (1.5e16, "1.5e+16"),
            (0.0001, "0.0001"),
            (123456789.0, "123456789.0"),
        ] {
            assert_eq!(float_repr(f), want);
        }
        assert_eq!(num_text(Some(&json!(100.0))), "100.0");
        assert_eq!(num_text(Some(&json!(1e-05))), "0.00001");
        assert_eq!(num_text(Some(&json!(68))), "68");
        assert_eq!(dec(Some(&json!(5.9))).map(|d| d.to_string()), Some("5.9".into()));
        assert_eq!(dec(Some(&json!(true))), None);
        assert_eq!(dec(Some(&json!("abc"))), None);
        assert_eq!(round(0.125, 2), 0.12);
        assert_eq!(round(64.45, 1), 64.5);
    }

    #[test]
    fn dumps_like_python() {
        // python3 -c 'import json; print(json.dumps({"b": [1, 2.5, None], "a": "é\n\x7f", "c": True}, sort_keys=True))'
        let v = json!({"b": [1, 2.5, null], "a": "é\n\u{7f}", "c": true});
        assert_eq!(
            dumps_sorted(&v),
            r#"{"a": "\u00e9\n\u007f", "b": [1, 2.5, null], "c": true}"#
        );
    }

    #[test]
    fn isoformat_like_python() {
        let p = |s: &str| fromisoformat_aware(s).map(|d| d.to_rfc3339());
        assert_eq!(p("2026-05-12T09:00:00+02:00"), Some("2026-05-12T09:00:00+02:00".into()));
        assert_eq!(p("2026-05-12T09:00+02:00"), Some("2026-05-12T09:00:00+02:00".into()));
        assert_eq!(p("2026-05-12T09+02:00"), Some("2026-05-12T09:00:00+02:00".into()));
        assert_eq!(
            p("2026-05-12T09:00:00.123456789+00:00"),
            Some("2026-05-12T09:00:00.123456+00:00".into())
        );
        assert_eq!(p("2026-05-12T09:00:00+0200"), Some("2026-05-12T09:00:00+02:00".into()));
        assert_eq!(p("20260512T090000+00:00"), Some("2026-05-12T09:00:00+00:00".into()));
        assert_eq!(p("2026-05-12 09:00:00"), None);
        assert_eq!(p("2026-05-12T24:00:00+00:00"), None);
        assert_eq!(splitlines(b"a\r\nb\rc\n\nd"), vec![&b"a"[..], b"b", b"c", b"", b"d"]);
    }
}
