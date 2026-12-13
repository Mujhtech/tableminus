//! CSV and JSON import: read a file, match its columns to a table's, and
//! write the statements that insert its rows.
//!
//! Values are typed by the table column they go to: numbers into numeric
//! columns stay numbers, `true`/`false` into boolean columns become
//! booleans, everything else is text (the server converts dates and the
//! like). Empty CSV fields can mean NULL; JSON says so itself.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

use anyhow::{Context as _, Result, bail};
use serde_json::Value as Json;
use tm_core::{ColumnInfo, Dialect, TableInfo, Value};

/// Rows per INSERT on engines that take several (`VALUES (…), (…)`).
pub const BATCH: usize = 500;

/// A file's rows, as text, under its column names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Csv {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Cells that are NULL whatever the options (JSON's `null`, a key a row
    /// lacks), as (row, column).
    pub nulls: BTreeSet<(usize, usize)>,
}

impl Csv {
    pub fn is_null(&self, row: usize, column: usize) -> bool {
        self.nulls.contains(&(row, column))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadOptions {
    /// `None`: guess from the first line.
    pub delimiter: Option<u8>,
    pub has_header: bool,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            delimiter: None,
            has_header: true,
        }
    }
}

/// The separator the first line uses most: comma, semicolon, tab or pipe.
pub fn sniff_delimiter(text: &str) -> u8 {
    let line = text.lines().next().unwrap_or_default();
    [b',', b';', b'\t', b'|']
        .into_iter()
        .max_by_key(|d| line.bytes().filter(|b| b == d).count())
        .filter(|d| line.as_bytes().contains(d))
        .unwrap_or(b',')
}

pub fn read(path: &Path, options: ReadOptions) -> Result<Csv> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    // Spreadsheet exports often start with a byte-order mark.
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).into_owned();
    parse(&text, options)
}

pub fn parse(text: &str, options: ReadOptions) -> Result<Csv> {
    let delimiter = options.delimiter.unwrap_or_else(|| sniff_delimiter(text));
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes());
    let mut records = reader.records();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let headers = if options.has_header {
        match records.next() {
            Some(record) => record?.iter().map(|h| h.trim().to_string()).collect(),
            None => bail!("the file is empty"),
        }
    } else {
        Vec::new()
    };
    for (line, record) in records.enumerate() {
        let record = record.with_context(|| format!("row {}", line + 1))?;
        rows.push(record.iter().map(String::from).collect());
    }
    let width = rows.iter().map(Vec::len).chain([headers.len()]).max().unwrap_or(0);
    let headers = if headers.is_empty() {
        (1..=width).map(|n| format!("column {n}")).collect()
    } else {
        headers
    };
    Ok(Csv { headers, rows, nulls: BTreeSet::new() })
}

/// Whether `text` (from a file named `name`) is JSON: by the file's
/// extension, else by its first character.
pub fn looks_like_json(name: &str, text: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if [".json", ".ndjson", ".jsonl"].iter().any(|ext| name.ends_with(ext)) {
        return true;
    }
    if name.ends_with(".csv") || name.ends_with(".tsv") {
        return false;
    }
    text.trim_start_matches('\u{feff}').trim_start().starts_with(['[', '{'])
}

/// A JSON file's rows: an array of objects, an object holding one such
/// array (`{"data": […]}`), a single object, or an object a line (NDJSON).
/// Keys become columns in the order they first appear; arrays of values
/// fill `column 1`, `column 2`…, and lone values `value`. Nested objects
/// and arrays stay JSON text; `null` and missing keys are NULL.
pub fn parse_json(text: &str) -> Result<Csv> {
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        bail!("the file is empty");
    }
    let items: Vec<Json> = match serde_json::from_str::<Json>(text) {
        Ok(Json::Array(items)) => items,
        Ok(Json::Object(object)) => {
            let mut lists = object.values().filter(|v| v.as_array().is_some_and(|a| a.iter().any(Json::is_object)));
            match (lists.next(), lists.next()) {
                (Some(Json::Array(items)), None) => items.clone(),
                _ => vec![Json::Object(object)],
            }
        }
        Ok(value) => vec![value],
        Err(err) if text.starts_with('[') => return Err(err).context("reading the JSON"),
        // Not one document: a document a line.
        Err(_) => text
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.trim().is_empty())
            .map(|(at, line)| serde_json::from_str(line).with_context(|| format!("line {}", at + 1)))
            .collect::<Result<_>>()?,
    };
    let mut headers: Vec<String> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut column = |name: String, headers: &mut Vec<String>| -> usize {
        *at.entry(name.clone()).or_insert_with(|| {
            headers.push(name);
            headers.len() - 1
        })
    };
    let mut cells: Vec<Vec<(usize, &Json)>> = Vec::with_capacity(items.len());
    for item in &items {
        cells.push(match item {
            Json::Object(object) => object.iter().map(|(key, v)| (column(key.clone(), &mut headers), v)).collect(),
            Json::Array(values) => {
                let mut at = |ix: usize, headers: &mut Vec<String>| column(format!("column {}", ix + 1), headers);
                values.iter().enumerate().map(|(ix, v)| (at(ix, &mut headers), v)).collect()
            }
            value => vec![(column("value".into(), &mut headers), value)],
        });
    }
    let mut rows = Vec::with_capacity(cells.len());
    let mut nulls = BTreeSet::new();
    for (row, values) in cells.into_iter().enumerate() {
        let mut fields: Vec<Option<String>> = vec![None; headers.len()];
        for (ix, value) in values {
            fields[ix] = match value {
                Json::Null => None,
                Json::String(s) => Some(s.clone()),
                Json::Bool(b) => Some(b.to_string()),
                Json::Number(n) => Some(n.to_string()),
                nested => Some(nested.to_string()),
            };
        }
        nulls.extend(fields.iter().enumerate().filter(|(_, f)| f.is_none()).map(|(ix, _)| (row, ix)));
        rows.push(fields.into_iter().map(Option::unwrap_or_default).collect());
    }
    Ok(Csv { headers, rows, nulls })
}

/// For each CSV column, the table column it goes to: same name (any
/// case, spaces and dashes as underscores); without a header, by position.
pub fn auto_map(csv: &Csv, columns: &[ColumnInfo], has_header: bool) -> Vec<Option<usize>> {
    let norm = |s: &str| s.trim().to_lowercase().replace([' ', '-'], "_");
    csv.headers
        .iter()
        .enumerate()
        .map(|(ix, header)| {
            if has_header {
                columns.iter().position(|c| norm(&c.name) == norm(header))
            } else {
                (ix < columns.len()).then_some(ix)
            }
        })
        .collect()
}

fn is_numeric(data_type: &str) -> bool {
    let t = data_type.to_lowercase();
    ["int", "num", "dec", "float", "double", "real", "serial", "money", "number"]
        .iter()
        .any(|k| t.contains(k))
        && !t.contains("interval")
}

fn is_bool(data_type: &str) -> bool {
    let t = data_type.to_lowercase();
    t.starts_with("bool") || t == "bit" || t == "tinyint(1)"
}

/// A CSV field as a value for a column of `data_type`.
pub fn typed(field: &str, data_type: &str, empty_as_null: bool) -> Value {
    if field.is_empty() && empty_as_null {
        return Value::Null;
    }
    let trimmed = field.trim();
    if is_bool(data_type) {
        match trimmed.to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "1" => return Value::Bool(true),
            "false" | "f" | "no" | "n" | "0" => return Value::Bool(false),
            _ => {}
        }
    }
    if is_numeric(data_type) || data_type.is_empty() {
        if let Ok(n) = trimmed.parse::<i64>() {
            return Value::Int(n);
        }
        // Keep exact decimals (and big numbers) as text the server parses.
        if is_numeric(data_type) && trimmed.parse::<f64>().is_ok_and(f64::is_finite) {
            return Value::Float(trimmed.parse().unwrap());
        }
    }
    Value::Text(field.to_string())
}

pub struct Plan<'a> {
    pub dialect: Dialect,
    pub table: &'a TableInfo,
    pub columns: &'a [ColumnInfo],
    /// From [`auto_map`], possibly changed by the user.
    pub mapping: &'a [Option<usize>],
    pub empty_as_null: bool,
}

/// The statements that insert every row, batched where the engine allows.
pub fn statements(csv: &Csv, plan: &Plan) -> Result<Vec<String>> {
    let pairs: Vec<(usize, &ColumnInfo)> = plan
        .mapping
        .iter()
        .enumerate()
        .filter_map(|(csv_col, target)| target.map(|t| (csv_col, &plan.columns[t])))
        .collect();
    if pairs.is_empty() {
        bail!("no CSV column is matched to a table column");
    }
    let d = plan.dialect;
    let value = |at: usize, row: &[String], csv_col: usize, column: &ColumnInfo| {
        if csv.is_null(at, csv_col) {
            return Value::Null;
        }
        let field = row.get(csv_col).map(String::as_str).unwrap_or_default();
        typed(field, &column.data_type, plan.empty_as_null)
    };
    let rows: Vec<(usize, &Vec<String>)> = csv.rows.iter().enumerate().collect();

    match d {
        Dialect::Mongo => {
            let collection = format!("db.getCollection({})", Dialect::Redis.literal(&Value::Text(plan.table.name.clone())));
            return Ok(rows
                .chunks(BATCH)
                .map(|chunk| {
                    let docs: Vec<String> = chunk
                        .iter()
                        .map(|(at, row)| {
                            let fields: Vec<String> = pairs
                                .iter()
                                .map(|(csv_col, column)| {
                                    // Untyped fields: numbers stay numbers.
                                    let value = value(*at, row, *csv_col, column);
                                    format!("{}: {}", Dialect::Redis.literal(&Value::Text(column.name.clone())), d.literal(&value))
                                })
                                .collect();
                            format!("{{{}}}", fields.join(", "))
                        })
                        .collect();
                    format!("{collection}.insertMany([{}])", docs.join(", "))
                })
                .collect());
        }
        Dialect::Redis => {
            let key = pairs.iter().find(|(_, c)| c.name == "key").map(|(i, _)| *i);
            let val = pairs.iter().find(|(_, c)| c.name == "value").map(|(i, _)| *i);
            let (Some(key), Some(val)) = (key, val) else {
                bail!("match a CSV column to `key` and one to `value`");
            };
            let quote = |s: &str| Dialect::Redis.literal(&Value::Text(s.to_string()));
            return Ok(csv
                .rows
                .iter()
                .map(|row| {
                    let field = |i: usize| row.get(i).map(String::as_str).unwrap_or_default();
                    format!("SET {} {}", quote(field(key)), quote(field(val)))
                })
                .collect());
        }
        _ => {}
    }

    let names = pairs.iter().map(|(_, c)| d.quote_ident(&c.name)).collect::<Vec<_>>().join(", ");
    let table = d.qualified(plan.table);
    let tuple = |(at, row): &(usize, &Vec<String>)| {
        let values: Vec<String> = pairs.iter().map(|(i, c)| d.literal(&value(*at, row, *i, c))).collect();
        format!("({})", values.join(", "))
    };
    // Oracle (before 23ai) and CQL take one row per INSERT.
    let batch = if matches!(d, Dialect::Oracle | Dialect::Cassandra) { 1 } else { BATCH };
    Ok(rows
        .chunks(batch)
        .map(|chunk| {
            let tuples: Vec<String> = chunk.iter().map(tuple).collect();
            format!("INSERT INTO {table} ({names}) VALUES {}", tuples.join(", "))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, ty: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: ty.into(),
            nullable: true,
            default: None,
            primary_key: false,
            comment: None,
            ..Default::default()
        }
    }

    #[test]
    fn reads_and_sniffs() {
        let csv = parse("id;Full Name;active\n1;\"Lovelace; Ada\";yes\n2;;0\n", ReadOptions::default()).unwrap();
        assert_eq!(csv.headers, vec!["id", "Full Name", "active"]);
        assert_eq!(csv.rows[0], vec!["1", "Lovelace; Ada", "yes"]);
        let bare = parse("1,a\n2,b", ReadOptions { delimiter: None, has_header: false }).unwrap();
        assert_eq!(bare.headers, vec!["column 1", "column 2"]);
        assert_eq!(bare.rows.len(), 2);
        assert_eq!(sniff_delimiter("a\tb\tc"), b'\t');
    }

    #[test]
    fn json_keys_become_columns() {
        let text = r#"[
            {"id": 1, "name": "Ada", "tags": ["math"], "meta": {"born": 1815}, "note": ""},
            {"id": 2, "name": null, "active": true}
        ]"#;
        let json = parse_json(text).unwrap();
        assert_eq!(json.headers, ["id", "name", "tags", "meta", "note", "active"]);
        assert_eq!(json.rows[0], ["1", "Ada", r#"["math"]"#, r#"{"born":1815}"#, "", ""]);
        assert_eq!(json.rows[1][5], "true");
        // `null` and missing keys are NULL; "" stays text.
        assert!(json.is_null(1, 1) && json.is_null(1, 4) && json.is_null(0, 5) && !json.is_null(0, 4));

        let columns =
            vec![column("id", "integer"), column("name", "text"), column("meta", "jsonb"), column("note", "text")];
        let mapping = auto_map(&json, &columns, true);
        let table = TableInfo::new("people");
        // JSON says what's null: "" stays empty text.
        let (dialect, empty_as_null) = (Dialect::Postgres, false);
        let plan = Plan { dialect, table: &table, columns: &columns, mapping: &mapping, empty_as_null };
        let values = r#"(1, 'Ada', '{"born":1815}', ''), (2, NULL, NULL, NULL)"#;
        let insert = r#"INSERT INTO "people" ("id", "name", "meta", "note") VALUES"#;
        assert_eq!(statements(&json, &plan).unwrap(), [format!("{insert} {values}")]);
    }

    #[test]
    fn json_comes_in_several_shapes() {
        let lines = parse_json("{\"a\": 1}\n\n{\"b\": \"x\", \"a\": 2}\n").unwrap();
        assert_eq!((lines.headers.clone(), lines.rows.clone()), (vec!["a".into(), "b".into()], vec![
            vec!["1".to_string(), String::new()],
            vec!["2".into(), "x".into()]
        ]));
        let wrapped = parse_json(r#"{"count": 2, "data": [{"a": 1}, {"a": 2}]}"#).unwrap();
        assert_eq!(wrapped.rows, [["1"], ["2"]]);
        let one = parse_json(r#"{"count": 2, "next": null}"#).unwrap();
        assert_eq!((one.headers.len(), one.rows.len()), (2, 1));
        let arrays = parse_json("[[1, \"a\"], [2]]").unwrap();
        assert_eq!(arrays.headers, ["column 1", "column 2"]);
        assert!(arrays.is_null(1, 1));
        let err = parse_json("{\"a\": 1}\n{\"a\": }\n").unwrap_err();
        assert_eq!(err.to_string(), "line 2");
        assert!(parse_json("[1, 2").is_err());
        assert!(looks_like_json("rows.ndjson", "") && looks_like_json("export", " [1]"));
        assert!(!looks_like_json("a.csv", "[x]"));
    }

    #[test]
    fn maps_and_types_values() {
        let csv = parse("ID,full-name,active,score,note,unused\n1,Ada,yes,1.50,,x\n", ReadOptions::default()).unwrap();
        let columns = vec![
            column("id", "integer"),
            column("full_name", "text"),
            column("active", "boolean"),
            column("score", "numeric(6,2)"),
            column("note", "varchar(20)"),
        ];
        let mapping = auto_map(&csv, &columns, true);
        assert_eq!(mapping, vec![Some(0), Some(1), Some(2), Some(3), Some(4), None]);
        let table = TableInfo::new("people");
        let plan = Plan {
            dialect: Dialect::Postgres,
            table: &table,
            columns: &columns,
            mapping: &mapping,
            empty_as_null: true,
        };
        assert_eq!(
            statements(&csv, &plan).unwrap(),
            vec![r#"INSERT INTO "people" ("id", "full_name", "active", "score", "note") VALUES (1, 'Ada', TRUE, 1.5, NULL)"#]
        );
        // Text columns keep leading zeros.
        assert_eq!(typed("007", "varchar", true), Value::from("007"));
        assert_eq!(typed("", "text", false), Value::from(""));
    }

    #[test]
    fn batches_rows_per_engine() {
        let text = (0..1001).map(|n| format!("{n}\n")).collect::<String>();
        let csv = parse(&text, ReadOptions { delimiter: Some(b','), has_header: false }).unwrap();
        let columns = vec![column("n", "int")];
        let table = TableInfo::new("t");
        let mapping = vec![Some(0)];
        let plan = |dialect| Plan { dialect, table: &table, columns: &columns, mapping: &mapping, empty_as_null: true };
        assert_eq!(statements(&csv, &plan(Dialect::Mysql)).unwrap().len(), 3);
        assert_eq!(statements(&csv, &plan(Dialect::Oracle)).unwrap().len(), 1001);
        let mongo = statements(&csv, &plan(Dialect::Mongo)).unwrap();
        assert!(mongo[0].starts_with(r#"db.getCollection("t").insertMany([{"n": 0}, {"n": 1}"#), "{}", &mongo[0][..60]);
    }

    #[test]
    fn reads_files_with_a_byte_order_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.csv");
        std::fs::write(&path, b"\xEF\xBB\xBFa,b\n1,2\n").unwrap();
        assert_eq!(read(&path, ReadOptions::default()).unwrap().headers, vec!["a", "b"]);
    }
}
