use std::{cmp::Ordering, fmt};

/// One cell, decoded into something a grid can draw and SQL can write back.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self, Value::Int(_) | Value::Float(_))
    }

    /// The value as a number, when it is one or is text that parses as one.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(v) => Some(*v as f64),
            Value::Float(v) => Some(*v),
            Value::Text(v) => v.trim().parse().ok(),
            _ => None,
        }
    }

    /// Ordering for client-side sorting: NULL first, numbers by value
    /// (including numbers stored as text), everything else as text. To sort
    /// many values, make a [`SortKey`] of each once.
    pub fn cmp_for_sort(&self, other: &Value) -> Ordering {
        SortKey::new(self).cmp(&SortKey::new(other))
    }
}

/// A value readied for sorting, ordered as [`Value::cmp_for_sort`] orders
/// values: text that reads as a number is parsed once, not at every
/// comparison, and text compares as it is, without copies.
#[derive(Clone, Copy, Debug)]
pub struct SortKey<'a> {
    value: &'a Value,
    number: Option<f64>,
}

impl<'a> SortKey<'a> {
    pub fn new(value: &'a Value) -> Self {
        Self { value, number: value.as_f64() }
    }

    pub fn cmp(&self, other: &SortKey) -> Ordering {
        use Value::*;
        match (self.value, other.value) {
            (Null, Null) => Ordering::Equal,
            (Null, _) => Ordering::Less,
            (_, Null) => Ordering::Greater,
            (Int(a), Int(b)) => a.cmp(b),
            (Bool(a), Bool(b)) => a.cmp(b),
            (Blob(a), Blob(b)) => a.cmp(b),
            (a, b) => match (self.number, other.number) {
                (Some(x), Some(y)) => x.total_cmp(&y),
                _ => match (a, b) {
                    (Text(a), Text(b)) => a.cmp(b),
                    (a, b) => a.to_string().cmp(&b.to_string()),
                },
            },
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "NULL"),
            Value::Bool(v) => write!(f, "{v}"),
            Value::Int(v) => write!(f, "{v}"),
            Value::Float(v) => write!(f, "{v}"),
            Value::Text(v) => write!(f, "{v}"),
            Value::Blob(bytes) => write!(f, "<BLOB {} bytes>", bytes.len()),
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::Text(value.to_string())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Value::Text(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Value::Int(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Value::Float(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Value::Bool(value)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map(Into::into).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_null_first_then_numbers_by_value() {
        let mut values = vec![
            Value::from("10"),
            Value::Null,
            Value::from("9"),
            Value::Int(3),
            Value::Float(9.5),
        ];
        values.sort_by(|a, b| a.cmp_for_sort(b));
        assert_eq!(
            values,
            vec![
                Value::Null,
                Value::Int(3),
                Value::from("9"),
                Value::Float(9.5),
                Value::from("10"),
            ]
        );
    }

    #[test]
    fn sorts_text_alphabetically() {
        let mut values = vec![Value::from("b"), Value::from("a"), Value::from("c")];
        values.sort_by(|a, b| a.cmp_for_sort(b));
        assert_eq!(values, vec![Value::from("a"), Value::from("b"), Value::from("c")]);
    }

    #[test]
    fn display_is_what_the_grid_shows() {
        assert_eq!(Value::Null.to_string(), "NULL");
        assert_eq!(Value::Blob(vec![1, 2, 3]).to_string(), "<BLOB 3 bytes>");
        assert_eq!(Value::Float(1.5).to_string(), "1.5");
        assert_eq!(Value::Bool(true).to_string(), "true");
    }
}
