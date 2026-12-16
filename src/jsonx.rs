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
