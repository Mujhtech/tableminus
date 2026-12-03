//! Turn a result set into text: files on export, the clipboard on copy.

use std::fmt::Write as _;

use tm_core::{Dialect, TableInfo, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    /// Tab-separated, which spreadsheets accept on paste.
    Tsv,
    /// An array of objects, one per row.
    Json,
    /// One `INSERT` per row.
    SqlInsert,
    Markdown,
}

impl Format {
    pub const ALL: [Format; 5] = [
        Format::Csv,
        Format::Tsv,
        Format::Json,
        Format::SqlInsert,
        Format::Markdown,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Format::Csv => "CSV",
            Format::Tsv => "TSV",
            Format::Json => "JSON",
            Format::SqlInsert => "SQL INSERT",
            Format::Markdown => "Markdown",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Json => "json",
            Format::SqlInsert => "sql",
            Format::Markdown => "md",
        }
    }
}

/// Where `INSERT` statements go and how they're spelled.
pub struct SqlTarget<'a> {
    pub dialect: Dialect,
    pub table: &'a TableInfo,
}

pub struct Options<'a> {
    pub include_header: bool,
    /// Needed for [`Format::SqlInsert`]; without it the table is `t`.
    pub sql: Option<SqlTarget<'a>>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self {
            include_header: true,
            sql: None,
        }
    }
}

pub fn export(format: Format, columns: &[String], rows: &[Vec<Value>], options: &Options) -> String {
    match format {
        Format::Csv => delimited(columns, rows, ',', options.include_header),
        Format::Tsv => delimited(columns, rows, '\t', options.include_header),
        Format::Json => json(columns, rows),
        Format::SqlInsert => inserts(columns, rows, options.sql.as_ref()),
        Format::Markdown => markdown(columns, rows),
    }
}

/// RFC 4180: quote fields holding the delimiter, quotes or line breaks.
/// NULL is written as an empty field.
fn delimited(columns: &[String], rows: &[Vec<Value>], delimiter: char, header: bool) -> String {
    let field = |text: &str| {
        if text.contains([delimiter, '"', '\n', '\r']) {
            format!("\"{}\"", text.replace('"', "\"\""))
        } else {
            text.to_string()
        }
    };
    let mut out = String::new();
    let mut line = |cells: Vec<String>| {
        out.push_str(&cells.join(&delimiter.to_string()));
        out.push_str("\r\n");
    };
    if header {
        line(columns.iter().map(|c| field(c)).collect());
    }
    for row in rows {
        line(
            row.iter()
                .map(|value| match value {
                    Value::Null => String::new(),
                    value => field(&value.to_string()),
                })
                .collect(),
        );
    }
    out
}

fn json_value(value: &Value) -> serde_json::Value {
    match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(v) => (*v).into(),
        Value::Int(v) => (*v).into(),
        Value::Float(v) => serde_json::Number::from_f64(*v)
            .map(serde_json::Value::Number)
            .unwrap_or_else(|| v.to_string().into()),
        Value::Text(v) => v.clone().into(),
        Value::Blob(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                write!(hex, "{byte:02x}").unwrap();
            }
            hex.into()
        }
    }
}

fn json(columns: &[String], rows: &[Vec<Value>]) -> String {
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let mut object = serde_json::Map::new();
            for (name, value) in columns.iter().zip(row) {
                object.insert(name.clone(), json_value(value));
            }
            serde_json::Value::Object(object)
        })
        .collect();
    serde_json::to_string_pretty(&rows).unwrap_or_default()
}

fn inserts(columns: &[String], rows: &[Vec<Value>], target: Option<&SqlTarget>) -> String {
    let dialect = target.map(|t| t.dialect).unwrap_or(Dialect::Postgres);
    let table = target
        .map(|t| dialect.qualified(t.table))
        .unwrap_or_else(|| dialect.quote_ident("t"));
    let names = columns
        .iter()
        .map(|c| dialect.quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = String::new();
    for row in rows {
        let values = row
            .iter()
            .map(|v| dialect.literal(v))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(out, "INSERT INTO {table} ({names}) VALUES ({values});").unwrap();
    }
    out
}

fn markdown(columns: &[String], rows: &[Vec<Value>]) -> String {
    let cell = |text: String| text.replace('|', "\\|").replace(['\n', '\r'], " ");
    let mut out = String::new();
    writeln!(
        out,
        "| {} |",
        columns.iter().map(|c| cell(c.clone())).collect::<Vec<_>>().join(" | ")
    )
    .unwrap();
    writeln!(out, "|{}", " --- |".repeat(columns.len())).unwrap();
    for row in rows {
        writeln!(
            out,
            "| {} |",
            row.iter()
                .map(|v| cell(v.to_string()))
                .collect::<Vec<_>>()
                .join(" | ")
        )
        .unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> (Vec<String>, Vec<Vec<Value>>) {
        (
            vec!["id".into(), "note".into(), "score".into()],
            vec![
                vec![Value::Int(1), Value::from("a, \"quoted\"\nline"), Value::Float(1.5)],
                vec![Value::Int(2), Value::Null, Value::Bool(true)],
            ],
        )
    }

    #[test]
    fn csv_quotes_only_when_needed() {
        let (columns, rows) = data();
        assert_eq!(
            export(Format::Csv, &columns, &rows, &Options::default()),
            "id,note,score\r\n1,\"a, \"\"quoted\"\"\nline\",1.5\r\n2,,true\r\n"
        );
    }

    #[test]
    fn tsv_without_header() {
        let (columns, rows) = data();
        let options = Options {
            include_header: false,
            sql: None,
        };
        let text = export(Format::Tsv, &columns, &rows[1..], &options);
        assert_eq!(text, "2\t\ttrue\r\n");
    }

    #[test]
    fn json_keeps_types() {
        let (columns, rows) = data();
        let text = export(Format::Json, &columns, &rows, &Options::default());
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed[0]["id"], 1);
        assert_eq!(parsed[0]["score"], 1.5);
        assert_eq!(parsed[1]["note"], serde_json::Value::Null);
        assert_eq!(parsed[1]["score"], true);
    }

    #[test]
    fn sql_inserts_use_the_dialect() {
        let (columns, rows) = data();
        let table = TableInfo::new("notes");
        let options = Options {
            include_header: true,
            sql: Some(SqlTarget {
                dialect: Dialect::Mysql,
                table: &table,
            }),
        };
        let text = export(Format::SqlInsert, &columns, &rows[1..], &options);
        assert_eq!(
            text,
            "INSERT INTO `notes` (`id`, `note`, `score`) VALUES (2, NULL, TRUE);\n"
        );
    }

    #[test]
    fn markdown_escapes_pipes() {
        let columns = vec!["a|b".to_string()];
        let rows = vec![vec![Value::from("x|y")]];
        assert_eq!(
            export(Format::Markdown, &columns, &rows, &Options::default()),
            "| a\\|b |\n| --- |\n| x\\|y |\n"
        );
    }
}
