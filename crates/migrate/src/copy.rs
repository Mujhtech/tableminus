//! Rows as `COPY … FROM STDIN` takes them: PostgreSQL's text format, each
//! value converted as its target column needs.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tm_core::Value;

/// How a column's values are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// As text, NUL bytes dropped (PostgreSQL text can't hold them).
    Text,
    /// `tinyint(1)` and `bit(1)`: 0 or 1.
    Bool,
    /// Text in UUID form, or 16 bytes.
    Uuid,
    Bytea,
    /// Dates and timestamps: one with a zero year, month or day (MySQL's
    /// zero date, or `2024-03-00`) becomes NULL.
    Temporal,
    /// Numbers and anything else, as they come.
    Plain,
}

/// What was changed on the way, per column.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Changed {
    pub nul_bytes: Vec<u64>,
    pub zero_dates: Vec<u64>,
}

impl Changed {
    /// Count `other`'s changes in too.
    pub fn add(&mut self, other: &Changed) {
        for (mine, theirs) in [(&mut self.nul_bytes, &other.nul_bytes), (&mut self.zero_dates, &other.zero_dates)] {
            mine.resize(mine.len().max(theirs.len()), 0);
            mine.iter_mut().zip(theirs).for_each(|(n, m)| *n += m);
        }
    }
}

/// Append `rows` to `out`, one line each.
pub fn encode(rows: &[Vec<Value>], kinds: &[Kind], out: &mut Vec<u8>, changed: &mut Changed) -> Result<()> {
    changed.nul_bytes.resize(kinds.len(), 0);
    changed.zero_dates.resize(kinds.len(), 0);
    for row in rows {
        for (ix, (value, kind)) in row.iter().zip(kinds).enumerate() {
            if ix > 0 {
                out.push(b'\t');
            }
            field(value, *kind, ix, out, changed)?;
        }
        out.push(b'\n');
    }
    Ok(())
}

fn field(value: &Value, kind: Kind, ix: usize, out: &mut Vec<u8>, changed: &mut Changed) -> Result<()> {
    match (kind, value) {
        (_, Value::Null) => out.extend_from_slice(b"\\N"),
        (Kind::Bool, value) => out.push(match value {
            Value::Bool(b) => if *b { b't' } else { b'f' },
            Value::Int(0) => b'f',
            Value::Int(1) => b't',
            Value::Blob(b) if b.as_slice() == [0] => b'f',
            Value::Blob(b) if b.as_slice() == [1] => b't',
            Value::Text(t) if t == "0" => b'f',
            Value::Text(t) if t == "1" => b't',
            other => bail!("{other} is not a boolean (0 or 1); cast the column to smallint"),
        }),
        (Kind::Uuid, Value::Blob(bytes)) if bytes.len() == 16 => {
            let hex = crate::mysql::hex(bytes);
            out.extend_from_slice(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]).as_bytes());
        }
        (Kind::Bytea, Value::Blob(bytes)) => bytea(bytes, out),
        (Kind::Bytea, Value::Text(text)) => bytea(text.as_bytes(), out),
        (Kind::Temporal, Value::Text(text)) if crate::types::zero_in_date(text) => {
            changed.zero_dates[ix] += 1;
            out.extend_from_slice(b"\\N");
        }
        (Kind::Text, Value::Text(text)) if text.contains('\0') => {
            changed.nul_bytes[ix] += 1;
            escape(&text.replace('\0', ""), out);
        }
        (_, Value::Text(text)) => escape(text, out),
        (_, Value::Int(n)) => out.extend_from_slice(n.to_string().as_bytes()),
        (_, Value::Float(f)) => out.extend_from_slice(f.to_string().as_bytes()),
        (_, Value::Bool(b)) => out.push(if *b { b't' } else { b'f' }),
        (_, Value::Blob(bytes)) => bytea(bytes, out),
    }
    Ok(())
}

/// `\x…` hex, its backslash escaped for the text format.
fn bytea(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(b"\\\\x");
    out.extend_from_slice(crate::mysql::hex(bytes).as_bytes());
}

fn escape(text: &str, out: &mut Vec<u8>) {
    for byte in text.bytes() {
        match byte {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b => out.push(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_text_format() {
        let kinds = [Kind::Plain, Kind::Text, Kind::Bool, Kind::Temporal, Kind::Bytea, Kind::Uuid, Kind::Plain];
        let rows = vec![
            vec![
                Value::Int(1),
                Value::from("tab\there\nback\\slash\0"),
                Value::Int(1),
                Value::from("0000-00-00 00:00:00"),
                Value::Blob(vec![0, 0xab]),
                Value::Blob((0..16).collect()),
                Value::Float(0.5),
            ],
            vec![Value::Null, Value::from(""), Value::Int(0), Value::from("2024-02-29"), Value::Null, Value::from("x"), Value::from("1.25")],
        ];
        let (mut out, mut changed) = (Vec::new(), Changed::default());
        encode(&rows, &kinds, &mut out, &mut changed).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1\ttab\\there\\nback\\\\slash\tt\t\\N\t\\\\x00ab\t00010203-0405-0607-0809-0a0b0c0d0e0f\t0.5\n\
             \\N\t\tf\t2024-02-29\t\\N\tx\t1.25\n"
        );
        assert_eq!(changed.nul_bytes, [0, 1, 0, 0, 0, 0, 0]);
        assert_eq!(changed.zero_dates, [0, 0, 0, 1, 0, 0, 0]);
        // A zero month, day or year is as far from PostgreSQL as the zero date.
        let (mut out, mut changed) = (Vec::new(), Changed::default());
        let dates = ["2024-00-15", "2024-03-00 10:00:00", "0000-01-01", "2024-03-01 00:00:00", "1000-01-01"];
        let rows: Vec<Vec<Value>> = dates.iter().map(|d| vec![Value::from(*d)]).collect();
        encode(&rows, &[Kind::Temporal], &mut out, &mut changed).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "\\N\n\\N\n\\N\n2024-03-01 00:00:00\n1000-01-01\n");
        assert_eq!(changed.zero_dates, [3]);
        let mut out = Vec::new();
        assert!(encode(&[vec![Value::Int(2)]], &[Kind::Bool], &mut out, &mut changed).is_err());
    }
}
