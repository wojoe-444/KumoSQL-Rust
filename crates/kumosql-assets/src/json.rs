//! An ordered JSON value for answers.
//!
//! The workspace's `serde_json` keeps object keys sorted (its `preserve_order` feature is off, and
//! turning it on would change the output of every other crate built alongside). An answer reads
//! best in the order it was written (`answer` first, then the fields, then `unknown` and `next`),
//! so answers are built from [`J`], whose objects keep insertion order, and serialized with
//! `serde_json` as compact text. The same input always gives the same bytes.

pub use indexmap::IndexMap;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::Value;

/// A JSON value whose objects keep the order their keys were added in.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum J {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(String),
    List(Vec<J>),
    Map(IndexMap<String, J>),
}

impl Serialize for J {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            J::Null => serializer.serialize_unit(),
            J::Bool(b) => serializer.serialize_bool(*b),
            J::Int(i) => serializer.serialize_i64(*i),
            J::UInt(u) => serializer.serialize_u64(*u),
            J::Float(f) if f.is_finite() => serializer.serialize_f64(*f),
            J::Float(_) => serializer.serialize_unit(),
            J::Str(s) => serializer.serialize_str(s),
            J::List(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            J::Map(map) => {
                let mut out = serializer.serialize_map(Some(map.len()))?;
                for (k, v) in map {
                    out.serialize_entry(k, v)?;
                }
                out.end()
            }
        }
    }
}

impl J {
    /// An empty object.
    pub fn map() -> J {
        J::Map(IndexMap::new())
    }

    /// Add `key: value` to an object (no effect on other values); returns `self` for chaining.
    pub fn with(mut self, key: &str, value: impl Into<J>) -> J {
        if let J::Map(map) = &mut self {
            map.insert(key.to_string(), value.into());
        }
        self
    }

    /// Insert into an object in place.
    pub fn insert(&mut self, key: &str, value: impl Into<J>) {
        if let J::Map(map) = self {
            map.insert(key.to_string(), value.into());
        }
    }

    pub fn get(&self, key: &str) -> Option<&J> {
        match self {
            J::Map(map) => map.get(key),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            J::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            J::Int(i) => Some(*i),
            J::UInt(u) => i64::try_from(*u).ok(),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[J]> {
        match self {
            J::List(items) => Some(items),
            _ => None,
        }
    }

    /// Alias for [`J::as_list`] matching `serde_json::Value::as_array`.
    pub fn as_array(&self) -> Option<&[J]> {
        self.as_list()
    }

    pub fn is_null(&self) -> bool {
        matches!(self, J::Null)
    }

    /// Compact JSON text.
    pub fn dump(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "null".into())
    }

    /// Bytes of the compact JSON text.
    pub fn size(&self) -> usize {
        self.dump().len()
    }

    /// As a plain `serde_json` value (object keys sorted).
    pub fn to_value(&self) -> Value {
        serde_json::from_str(&self.dump()).unwrap_or(Value::Null)
    }
}

impl std::ops::Index<usize> for J {
    type Output = J;

    fn index(&self, index: usize) -> &Self::Output {
        match self {
            J::List(items) => items.get(index).unwrap_or(&J::Null),
            _ => &J::Null,
        }
    }
}

impl std::ops::Index<&str> for J {
    type Output = J;

    fn index(&self, key: &str) -> &Self::Output {
        self.get(key).unwrap_or(&J::Null)
    }
}

impl PartialEq<&str> for J {
    fn eq(&self, other: &&str) -> bool {
        matches!(self, J::Str(s) if s == *other)
    }
}

impl From<&Value> for J {
    fn from(value: &Value) -> J {
        match value {
            Value::Null => J::Null,
            Value::Bool(b) => J::Bool(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    J::Int(i)
                } else if let Some(u) = n.as_u64() {
                    J::UInt(u)
                } else {
                    J::Float(n.as_f64().unwrap_or(0.0))
                }
            }
            Value::String(s) => J::Str(s.clone()),
            Value::Array(items) => J::List(items.iter().map(J::from).collect()),
            Value::Object(map) => {
                J::Map(map.iter().map(|(k, v)| (k.clone(), J::from(v))).collect())
            }
        }
    }
}

impl From<Value> for J {
    fn from(value: Value) -> J {
        J::from(&value)
    }
}

impl From<&str> for J {
    fn from(value: &str) -> J {
        J::Str(value.to_string())
    }
}

impl From<String> for J {
    fn from(value: String) -> J {
        J::Str(value)
    }
}

impl From<&String> for J {
    fn from(value: &String) -> J {
        J::Str(value.clone())
    }
}

impl From<bool> for J {
    fn from(value: bool) -> J {
        J::Bool(value)
    }
}

macro_rules! from_int {
    ($($t:ty),*) => {$(
        impl From<$t> for J {
            fn from(value: $t) -> J {
                J::Int(value as i64)
            }
        }
    )*};
}
from_int!(i32, i64, u32);

impl From<u64> for J {
    fn from(value: u64) -> J {
        J::UInt(value)
    }
}

impl From<usize> for J {
    fn from(value: usize) -> J {
        J::UInt(value as u64)
    }
}

impl From<f64> for J {
    fn from(value: f64) -> J {
        J::Float(value)
    }
}

impl<T: Into<J>> From<Vec<T>> for J {
    fn from(items: Vec<T>) -> J {
        J::List(items.into_iter().map(Into::into).collect())
    }
}

impl<T: Into<J>> From<Option<T>> for J {
    fn from(value: Option<T>) -> J {
        value.map(Into::into).unwrap_or(J::Null)
    }
}

impl From<IndexMap<String, J>> for J {
    fn from(map: IndexMap<String, J>) -> J {
        J::Map(map)
    }
}

/// Build an ordered object: `obj! { "check" => "types", "what" => text }`.
#[macro_export]
macro_rules! obj {
    () => { $crate::json::J::map() };
    ($($key:expr => $value:expr),+ $(,)?) => {{
        let mut map = $crate::json::IndexMap::<String, $crate::json::J>::new();
        $( map.insert(($key).to_string(), $crate::json::J::from($value)); )+
        $crate::json::J::Map(map)
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_insertion_order_and_is_compact() {
        let value = obj! {"zeta" => 1, "alpha" => "a", "list" => vec![J::Null, J::Bool(true)]};
        assert_eq!(value.dump(), r#"{"zeta":1,"alpha":"a","list":[null,true]}"#);
        assert_eq!(value.size(), value.dump().len());
    }

    #[test]
    fn non_finite_floats_are_null() {
        assert_eq!(J::Float(f64::NAN).dump(), "null");
        assert_eq!(
            J::from(serde_json::json!({"b": 1.5, "a": [1]})).dump(),
            r#"{"a":[1],"b":1.5}"#
        );
    }

    #[test]
    fn indexing_and_str_eq_match_value() {
        let list = J::from(vec!["first", "second"]);
        assert_eq!(list[0], "first");
        assert_eq!(list.as_array().unwrap().len(), 2);
        assert!(list[9].is_null());
        let map = obj! {"k" => "v"};
        assert_eq!(map["k"], "v");
        assert!(map["missing"].is_null());
    }
}
