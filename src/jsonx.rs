//! JSON numbers as Go writes them: integral floats without a fraction.

use serde_json::{Number, Value};

pub fn num(v: f64) -> Value {
    if !v.is_finite() {
        return Value::from(0);
    }
    if v == v.trunc() && v.abs() < 1e15 {
        return Value::from(v as i64);
    }
    Number::from_f64(v).map(Value::Number).unwrap_or(Value::from(0))
}

/// json.Encoder.Encode: HTML characters escaped, then a newline.
pub fn encode(v: &Value) -> Vec<u8> {
    let s = serde_json::to_string(v).unwrap_or_else(|_| "null".into());
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('\n');
    out.into_bytes()
}

/// The first JSON value of a body, as json.Decoder.Decode reads it:
/// anything after it is not looked at.
pub fn decode_first(b: &[u8]) -> Result<Value, String> {
    let mut it = serde_json::Deserializer::from_slice(b).into_iter::<Value>();
    match it.next() {
        Some(Ok(v)) => Ok(v),
        Some(Err(e)) => Err(e.to_string()),
        None => Err("EOF".into()),
    }
}

/// A field of a JSON object as Go's decoder finds it: an exact name, else
/// one that matches ignoring case; the last such key wins.
pub fn field<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    let m = v.as_object()?;
    if let Some(x) = m.get(name) {
        return Some(x);
    }
    m.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).last().map(|(_, v)| v)
}

/// A string field into a Go struct: null or absent leaves "", another
/// type is an error.
pub fn str_field(v: &Value, name: &str) -> Result<String, String> {
    match field(v, name) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("json: cannot unmarshal into Go struct field .{} of type string", name)),
    }
}

pub fn bool_field(v: &Value, name: &str) -> Result<bool, String> {
    match field(v, name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("json: cannot unmarshal into Go struct field .{} of type bool", name)),
    }
}

/// Decoding into a struct needs an object or null at the top.
pub fn want_object(v: &Value) -> Result<(), String> {
    match v {
        Value::Object(_) | Value::Null => Ok(()),
        _ => Err("json: cannot unmarshal into Go value of type struct".into()),
    }
}
