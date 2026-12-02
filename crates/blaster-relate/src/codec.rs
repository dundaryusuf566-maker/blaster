//! The only place that touches `relate::Value` constructors and variants, so
//! that API differences between Relate releases are fixed in one file.

use relate::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

pub fn s(v: &str) -> Value {
    Value::String(v.into())
}

pub fn int(v: i64) -> Value {
    Value::Int(v)
}

// Relate 1.5: `Value::List(Arc<Vec<Value>>)`, `Value::Map(Arc<BTreeMap<String, Value>>)`.
pub fn list(v: Vec<Value>) -> Value {
    Value::List(Arc::new(v))
}

pub fn map(m: BTreeMap<String, Value>) -> Value {
    Value::Map(Arc::new(m))
}

pub fn as_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.to_string()),
        _ => None,
    }
}

pub fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        _ => None,
    }
}

pub fn as_str_list(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::List(items) => Some(items.iter().filter_map(as_string).collect()),
        _ => None,
    }
}

pub fn floats(v: &[f32]) -> Value {
    list(v.iter().map(|x| Value::Float(*x as f64)).collect())
}

pub fn as_float(v: &Value) -> Option<f64> {
    match v {
        Value::Float(f) => Some(*f),
        Value::Int(i) => Some(*i as f64),
        _ => None,
    }
}
