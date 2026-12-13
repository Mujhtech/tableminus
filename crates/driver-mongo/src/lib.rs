//! MongoDB driver.
//!
//! Collections show as tables; their columns are the fields of a sample of
//! documents, and nested documents and arrays display as JSON. The filter
//! box takes a query document (`{ age: { $gt: 30 } }`). The editor runs
//! mongosh-style calls: `db.users.find({...}).sort({...}).limit(10)`.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use mongodb::{
    bson::{Bson, Document, doc},
    error::{ErrorKind, WriteFailure},
    results::CollectionType,
    sync::{Client, Collection, Database as MongoDatabase},
};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, IndexInfo, QueryResult, TableInfo, TableKind, TableStats, Value,
};

/// Rows a `find` returns when the statement sets no limit.
const DEFAULT_LIMIT: i64 = 1000;
/// Documents read to work out a collection's columns.
const SAMPLE: i64 = 100;

pub struct Mongo {
    db: MongoDatabase,
    client: Client,
}

impl Mongo {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let uri = uri(config);
        let client = Client::with_uri_str(&uri).context("reading the connection URI")?;
        let name = if !config.database.is_empty() {
            config.database.clone()
        } else {
            client
                .default_database()
                .map(|db| db.name().to_string())
                .unwrap_or_else(|| "test".into())
        };
        let db = client.database(&name);
        db.run_command(doc! { "ping": 1 }).run().context("connecting")?;
        Ok(Self { db, client })
    }

    fn collection(&self, name: &str) -> Collection<Document> {
        self.db.collection(name)
    }
}

/// The URI to connect with: the `uri` option or one built from the fields,
/// with the user and password (kept apart, in the keychain) put back in.
fn uri(config: &ConnectionConfig) -> String {
    let mut uri = match config.option("uri") {
        "" => {
            let host = if config.host.is_empty() { "127.0.0.1" } else { &config.host };
            let port = if config.port == 0 { 27017 } else { config.port };
            let mut options = Vec::new();
            if !config.user.is_empty() {
                let source = config.option("auth_source").trim();
                options.push(format!("authSource={}", encode(if source.is_empty() { "admin" } else { source })));
            }
            if config.flag("tls") {
                options.push("tls=true".into());
            }
            let ca = config.option("sslrootcert").trim();
            if !ca.is_empty() {
                options.push(format!("tlsCAFile={}", encode(ca)));
            }
            let query = if options.is_empty() { String::new() } else { format!("?{}", options.join("&")) };
            format!("mongodb://{host}:{port}/{query}")
        }
        uri => uri.to_string(),
    };
    let (_, credentials) = tm_core::split_uri_credentials(&uri);
    if credentials.is_none()
        && !config.user.is_empty()
        && let Some(at) = uri.find("://").map(|i| i + 3)
    {
        let mut auth = encode(&config.user);
        if !config.password.is_empty() {
            auth.push(':');
            auth.push_str(&encode(&config.password));
        }
        uri.insert_str(at, &format!("{auth}@"));
    }
    if !uri.contains("serverSelectionTimeoutMS") {
        let joiner = if uri.contains('?') { "&" } else if has_path(&uri) { "?" } else { "/?" };
        uri.push_str(joiner);
        uri.push_str("serverSelectionTimeoutMS=10000");
    }
    uri
}

fn has_path(uri: &str) -> bool {
    uri.split_once("://").is_some_and(|(_, rest)| rest.contains('/'))
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The shell language.

/// What a statement acts on.
#[derive(Debug, PartialEq)]
pub enum Target {
    /// `show collections`, `show dbs`.
    Show(String),
    /// `db.runCommand(...)`, `db.getCollectionNames()`.
    Db,
    Collection(String),
}

#[derive(Debug, PartialEq)]
pub struct Call {
    pub name: String,
    pub args: Vec<Bson>,
}

/// Parse `db.users.find({ a: 1 }).limit(5)` into its target and calls.
pub fn parse_statement(text: &str) -> Result<(Target, Vec<Call>)> {
    let text = text.trim().trim_end_matches(';').trim();
    if let Some(what) = text.strip_prefix("show ").or_else(|| text.strip_prefix("show\t")) {
        return Ok((Target::Show(what.trim().to_string()), vec![]));
    }
    if let Some(name) = text.strip_prefix("use ") {
        bail!("pick the database `{}` in the connection settings instead of `use`", name.trim());
    }
    let rest = text
        .strip_prefix("db")
        .filter(|r| r.starts_with(['.', '[']))
        .ok_or_else(|| anyhow!("statements start with db., such as db.users.find({{}})"))?;

    // Segments: `.name`, `.name(args)` or `["name"]`.
    let bytes = rest.as_bytes();
    let mut segments: Vec<(String, Option<String>)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            c if c.is_ascii_whitespace() => i += 1,
            b'.' => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$' | b'-')) {
                    i += 1;
                }
                if start == i {
                    bail!("expected a name after `.`");
                }
                let name = rest[start..i].to_string();
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'(') {
                    let end = closing(rest, i)?;
                    segments.push((name, Some(rest[i + 1..end].to_string())));
                    i = end + 1;
                } else {
                    segments.push((name, None));
                }
            }
            b'[' => {
                let end = closing(rest, i)?;
                let name: String = json5::from_str(rest[i + 1..end].trim())
                    .map_err(|_| anyhow!("expected a quoted collection name inside [ ]"))?;
                segments.push((name, None));
                i = end + 1;
            }
            _ => bail!("unexpected `{}`", &rest[i..].chars().next().unwrap_or(' ')),
        }
    }

    // `getCollection("x")`, or the names before the first call (which may
    // contain dots: `db.system.views.find()`).
    let mut segments = segments.into_iter().peekable();
    let target = match segments.peek() {
        Some((name, Some(args))) if name == "getCollection" => {
            let args = parse_args(args)?;
            segments.next();
            match args.first() {
                Some(Bson::String(name)) => Target::Collection(name.clone()),
                _ => bail!("getCollection takes a collection name"),
            }
        }
        Some((_, None)) => {
            let mut names = Vec::new();
            while let Some((name, None)) = segments.peek() {
                names.push(name.clone());
                segments.next();
            }
            Target::Collection(names.join("."))
        }
        _ => Target::Db,
    };
    let calls = segments
        .map(|(name, args)| {
            let args = args.ok_or_else(|| anyhow!("`.{name}` needs parentheses: .{name}()"))?;
            Ok(Call {
                args: parse_args(&args)?,
                name,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if calls.is_empty() {
        bail!("nothing to run: add a call such as .find()");
    }
    Ok((target, calls))
}

/// The index of the bracket closing the one at `open`, skipping strings.
fn closing(text: &str, open: usize) -> Result<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    bail!("unclosed `{}`", bytes[open] as char)
}

/// Call arguments (JSON5 with shell helpers) as BSON.
pub fn parse_args(text: &str) -> Result<Vec<Bson>> {
    let json = shell_to_json5(text)?;
    let values: Vec<serde_json::Value> =
        json5::from_str(&format!("[{json}]")).map_err(|e| anyhow!("can't read the arguments: {e}"))?;
    values
        .into_iter()
        .map(|v| Bson::try_from(v).map_err(|e| anyhow!("{e}")))
        .collect()
}

/// A filter from the filter box: a document, with or without its braces.
pub fn parse_filter(text: Option<&str>) -> Result<Document> {
    let text = text.map(str::trim).unwrap_or_default();
    if text.is_empty() {
        return Ok(Document::new());
    }
    let text = if text.starts_with('{') { text.to_string() } else { format!("{{{text}}}") };
    match parse_args(&text)?.pop() {
        Some(Bson::Document(doc)) => Ok(doc),
        _ => bail!("the filter must be a document, such as {{ name: \"Ada\" }}"),
    }
}

/// Rewrite mongosh helpers as extended JSON: `ObjectId("…")` → `{"$oid": "…"}`,
/// `ISODate("…")` / `new Date("…")` → `{"$date": "…"}`, `NumberLong(5)` →
/// `{"$numberLong": "5"}`, `NumberDecimal("1.5")`, `NumberInt(5)`, and
/// `new Date()` → now.
pub fn shell_to_json5(text: &str) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' || c == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != c {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            out.push_str(&text[start..i]);
            continue;
        }
        // A regex literal where a value can start: `name: /^A/i`.
        if c == b'/' && matches!(out.trim_end().chars().last(), None | Some(':' | ',' | '[' | '(')) {
            let mut j = i + 1;
            let mut in_class = false;
            while j < bytes.len() && (bytes[j] != b'/' || in_class) {
                match bytes[j] {
                    b'\\' => j += 1,
                    b'[' => in_class = true,
                    b']' => in_class = false,
                    b'\n' => bail!("unterminated regular expression"),
                    _ => {}
                }
                j += 1;
            }
            if j >= bytes.len() {
                bail!("unterminated regular expression");
            }
            let pattern = &text[i + 1..j];
            let mut k = j + 1;
            while k < bytes.len() && bytes[k].is_ascii_alphabetic() {
                k += 1;
            }
            let mut flags: Vec<char> = text[j + 1..k].chars().collect();
            flags.sort_unstable();
            out.push_str(&format!(
                "{{\"$regularExpression\": {{\"pattern\": {}, \"options\": {}}}}}",
                serde_json::to_string(pattern)?,
                serde_json::to_string(&flags.into_iter().collect::<String>())?
            ));
            i = k;
            continue;
        }
        if c.is_ascii_alphabetic() && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_' || bytes[i - 1] == b'$')) {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let mut word = &text[start..i];
            let mut j = i;
            // `new Date(...)`
            if word == "new" {
                let after = text[j..].trim_start();
                let skipped = text[j..].len() - after.len();
                let k = j + skipped;
                let mut e = k;
                while e < bytes.len() && bytes[e].is_ascii_alphanumeric() {
                    e += 1;
                }
                word = &text[k..e];
                j = e;
            }
            let helper = matches!(
                word,
                "ObjectId" | "ISODate" | "Date" | "NumberLong" | "NumberInt" | "NumberDecimal" | "Timestamp"
            );
            let open = j + (text[j..].len() - text[j..].trim_start().len());
            if helper && bytes.get(open) == Some(&b'(') {
                let end = closing(text, open)?;
                let arg = text[open + 1..end].trim();
                let unquoted = arg.trim_matches(['"', '\'']);
                let quoted = serde_json::to_string(unquoted)?;
                out.push_str(&match word {
                    "ObjectId" => format!("{{\"$oid\": {quoted}}}"),
                    "ISODate" | "Date" if arg.is_empty() => {
                        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
                        format!("{{\"$date\": {{\"$numberLong\": \"{now}\"}}}}")
                    }
                    "ISODate" | "Date" if unquoted.chars().all(|c| c.is_ascii_digit()) => {
                        format!("{{\"$date\": {{\"$numberLong\": \"{unquoted}\"}}}}")
                    }
                    "ISODate" | "Date" => format!("{{\"$date\": {quoted}}}"),
                    "NumberLong" => format!("{{\"$numberLong\": {quoted}}}"),
                    "NumberDecimal" => format!("{{\"$numberDecimal\": {quoted}}}"),
                    "NumberInt" => format!("{{\"$numberInt\": {quoted}}}"),
                    _ => {
                        let (t, inc) = unquoted.split_once(',').unwrap_or((unquoted, "0"));
                        format!("{{\"$timestamp\": {{\"t\": {}, \"i\": {}}}}}", t.trim(), inc.trim())
                    }
                });
                i = end + 1;
                continue;
            }
            out.push_str(&text[start..i]);
            continue;
        }
        out.push(c as char);
        // Keep multi-byte characters whole.
        if !c.is_ascii() {
            out.pop();
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Documents as rows.

fn cell(value: &Bson) -> Value {
    match value {
        Bson::Null | Bson::Undefined => Value::Null,
        Bson::Double(f) => Value::Float(*f),
        Bson::Int32(n) => Value::Int(*n as i64),
        Bson::Int64(n) => Value::Int(*n),
        Bson::Boolean(b) => Value::Bool(*b),
        Bson::String(s) => Value::Text(s.clone()),
        Bson::ObjectId(id) => Value::Text(id.to_hex()),
        Bson::DateTime(at) => Value::Text(at.try_to_rfc3339_string().unwrap_or_else(|_| at.to_string())),
        Bson::Decimal128(d) => Value::Text(d.to_string()),
        Bson::Binary(b) => Value::Blob(b.bytes.clone()),
        Bson::Symbol(s) => Value::Text(s.clone()),
        other => Value::Text(other.clone().into_relaxed_extjson().to_string()),
    }
}

/// BSON type names, as `$type` uses them.
fn type_name(value: &Bson) -> &'static str {
    match value {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Document(_) => "object",
        Bson::Array(_) => "array",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::Boolean(_) => "bool",
        Bson::DateTime(_) => "date",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::Int32(_) => "int",
        Bson::Timestamp(_) => "timestamp",
        Bson::Int64(_) => "long",
        Bson::Decimal128(_) => "decimal",
        _ => "other",
    }
}

/// Field names in the order they first appear, `_id` first.
fn field_names<'a>(docs: impl IntoIterator<Item = &'a Document>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for doc in docs {
        for key in doc.keys() {
            if !names.contains(key) {
                names.push(key.clone());
            }
        }
    }
    if let Some(ix) = names.iter().position(|n| n == "_id") {
        let id = names.remove(ix);
        names.insert(0, id);
    }
    names
}

pub fn documents_to_result(docs: &[Document]) -> QueryResult {
    let columns = field_names(docs);
    let rows = docs
        .iter()
        .map(|doc| {
            columns
                .iter()
                .map(|c| doc.get(c).map(cell).unwrap_or(Value::Null))
                .collect()
        })
        .collect();
    QueryResult {
        // An empty result still needs a column to show as a grid.
        columns: if columns.is_empty() { vec!["_id".into()] } else { columns },
        rows,
        ..Default::default()
    }
}

fn values_result(column: &str, values: impl IntoIterator<Item = Bson>) -> QueryResult {
    QueryResult {
        columns: vec![column.into()],
        rows: values.into_iter().map(|v| vec![cell(&v)]).collect(),
        ..Default::default()
    }
}

fn written(n: u64) -> QueryResult {
    QueryResult {
        affected: Some(n),
        ..Default::default()
    }
}

fn doc_arg(call: &Call, ix: usize) -> Result<Document> {
    match call.args.get(ix) {
        None => Ok(Document::new()),
        Some(Bson::Document(doc)) => Ok(doc.clone()),
        Some(other) => bail!("{}: argument {} should be a document, not {}", call.name, ix + 1, type_name(other)),
    }
}

fn required_doc(call: &Call, ix: usize) -> Result<Document> {
    if call.args.len() <= ix {
        bail!("{} needs {} argument(s)", call.name, ix + 1);
    }
    doc_arg(call, ix)
}

fn int_arg(call: &Call) -> Result<i64> {
    match call.args.first() {
        Some(Bson::Int32(n)) => Ok(*n as i64),
        Some(Bson::Int64(n)) => Ok(*n),
        Some(Bson::Double(f)) if f.fract() == 0.0 => Ok(*f as i64),
        _ => bail!("{} takes a number", call.name),
    }
}

fn pipeline(call: &Call) -> Result<Vec<Document>> {
    match call.args.first() {
        Some(Bson::Array(stages)) => stages
            .iter()
            .map(|s| match s {
                Bson::Document(d) => Ok(d.clone()),
                _ => bail!("pipeline stages are documents"),
            })
            .collect(),
        // `aggregate(stage1, stage2)`, as mongosh also allows.
        Some(Bson::Document(_)) => call
            .args
            .iter()
            .map(|s| match s {
                Bson::Document(d) => Ok(d.clone()),
                _ => bail!("pipeline stages are documents"),
            })
            .collect(),
        _ => Ok(vec![]),
    }
}

impl Mongo {
    fn run(&self, statement: &str) -> Result<QueryResult> {
        let (target, calls) = parse_statement(statement)?;
        let name = match target {
            Target::Show(what) => {
                return match what.as_str() {
                    "collections" | "tables" => {
                        Ok(values_result("collection", self.db.list_collection_names().run()?.into_iter().map(Bson::String)))
                    }
                    "dbs" | "databases" => Ok(values_result(
                        "database",
                        self.client.list_database_names().run()?.into_iter().map(Bson::String),
                    )),
                    other => bail!("show {other} isn't supported; try show collections or show dbs"),
                };
            }
            Target::Db => return self.run_db(&calls),
            Target::Collection(name) => name,
        };
        let coll = self.collection(&name);
        let (first, chain) = calls.split_first().expect("parse_statement returns calls");
        let check_chain = |allowed: &[&str]| -> Result<()> {
            match chain.iter().find(|c| !allowed.contains(&c.name.as_str())) {
                Some(c) => bail!(".{}() can't follow .{}()", c.name, first.name),
                None => Ok(()),
            }
        };
        match first.name.as_str() {
            "find" => {
                check_chain(&["sort", "limit", "skip", "projection", "toArray", "pretty"])?;
                let mut find = coll.find(doc_arg(first, 0)?);
                if first.args.len() > 1 {
                    find = find.projection(doc_arg(first, 1)?);
                }
                let mut limit = DEFAULT_LIMIT;
                for call in chain {
                    find = match call.name.as_str() {
                        "sort" => find.sort(doc_arg(call, 0)?),
                        "skip" => find.skip(int_arg(call)? as u64),
                        "limit" => {
                            limit = int_arg(call)?;
                            find
                        }
                        "projection" => find.projection(doc_arg(call, 0)?),
                        _ => find,
                    };
                }
                let docs = find.limit(limit).run()?.collect::<mongodb::error::Result<Vec<_>>>()?;
                Ok(documents_to_result(&docs))
            }
            "findOne" => {
                check_chain(&[])?;
                let mut find = coll.find_one(doc_arg(first, 0)?);
                if first.args.len() > 1 {
                    find = find.projection(doc_arg(first, 1)?);
                }
                Ok(documents_to_result(&find.run()?.into_iter().collect::<Vec<_>>()))
            }
            "aggregate" => {
                check_chain(&["toArray", "pretty"])?;
                let docs = coll
                    .aggregate(pipeline(first)?)
                    .run()?
                    .take(DEFAULT_LIMIT as usize)
                    .collect::<mongodb::error::Result<Vec<_>>>()?;
                Ok(documents_to_result(&docs))
            }
            "countDocuments" | "count" => {
                check_chain(&[])?;
                let n = coll.count_documents(doc_arg(first, 0)?).run()?;
                Ok(values_result("count", [Bson::Int64(n as i64)]))
            }
            "estimatedDocumentCount" => {
                check_chain(&[])?;
                let n = coll.estimated_document_count().run()?;
                Ok(values_result("count", [Bson::Int64(n as i64)]))
            }
            "distinct" => {
                check_chain(&[])?;
                let Some(Bson::String(field)) = first.args.first() else {
                    bail!("distinct takes a field name");
                };
                let values = coll.distinct(field, doc_arg(first, 1)?).run()?;
                Ok(values_result(field, values))
            }
            "getIndexes" => {
                check_chain(&[])?;
                let indexes = coll.list_indexes().run()?.collect::<mongodb::error::Result<Vec<_>>>()?;
                let docs: Vec<Document> = indexes
                    .into_iter()
                    .map(|index| {
                        let options = index.options.unwrap_or_default();
                        doc! {
                            "name": options.name.unwrap_or_default(),
                            "key": index.keys,
                            "unique": options.unique.unwrap_or(false),
                        }
                    })
                    .collect();
                Ok(documents_to_result(&docs))
            }
            "insertOne" => {
                check_chain(&[])?;
                coll.insert_one(required_doc(first, 0)?).run()?;
                Ok(written(1))
            }
            "insertMany" => {
                check_chain(&[])?;
                let docs = pipeline(first)?;
                if docs.is_empty() {
                    bail!("insertMany takes an array of documents");
                }
                Ok(written(coll.insert_many(docs).run()?.inserted_ids.len() as u64))
            }
            "updateOne" | "updateMany" => {
                check_chain(&[])?;
                let filter = required_doc(first, 0)?;
                let update: mongodb::options::UpdateModifications = match first.args.get(1) {
                    Some(Bson::Document(d)) => d.clone().into(),
                    Some(Bson::Array(_)) => pipeline(&Call {
                        name: first.name.clone(),
                        args: first.args[1..].to_vec(),
                    })?
                    .into(),
                    _ => bail!("{} needs a filter and an update", first.name),
                };
                let result = if first.name == "updateOne" {
                    coll.update_one(filter, update).run()?
                } else {
                    coll.update_many(filter, update).run()?
                };
                Ok(written(result.modified_count))
            }
            "replaceOne" => {
                check_chain(&[])?;
                let result = coll.replace_one(required_doc(first, 0)?, required_doc(first, 1)?).run()?;
                Ok(written(result.modified_count))
            }
            "deleteOne" | "deleteMany" => {
                check_chain(&[])?;
                // An empty filter must be written out: `deleteMany({})`.
                let filter = required_doc(first, 0)?;
                let result = if first.name == "deleteOne" {
                    coll.delete_one(filter).run()?
                } else {
                    coll.delete_many(filter).run()?
                };
                Ok(written(result.deleted_count))
            }
            "drop" => {
                check_chain(&[])?;
                coll.drop().run()?;
                Ok(written(0))
            }
            "createIndex" => {
                check_chain(&[])?;
                let options = doc_arg(first, 1)?;
                let mut index_options = mongodb::options::IndexOptions::default();
                index_options.unique = options.get_bool("unique").ok();
                index_options.name = options.get_str("name").ok().map(String::from);
                let model = mongodb::IndexModel::builder()
                    .keys(required_doc(first, 0)?)
                    .options(index_options)
                    .build();
                let created = coll.create_index(model).run()?;
                Ok(values_result("index", [Bson::String(created.index_name)]))
            }
            other => bail!("{other}() isn't supported on collections"),
        }
    }

    fn run_db(&self, calls: &[Call]) -> Result<QueryResult> {
        let [call] = calls else {
            bail!("db.{}() can't be chained", calls[0].name);
        };
        match call.name.as_str() {
            "runCommand" | "adminCommand" => {
                let command = required_doc(call, 0)?;
                let reply = if call.name == "adminCommand" {
                    self.client.database("admin").run_command(command).run()?
                } else {
                    self.db.run_command(command).run()?
                };
                Ok(documents_to_result(&[reply]))
            }
            "getCollectionNames" => Ok(values_result(
                "collection",
                self.db.list_collection_names().run()?.into_iter().map(Bson::String),
            )),
            "createCollection" => {
                let Some(Bson::String(name)) = call.args.first() else {
                    bail!("createCollection takes a name");
                };
                self.db.create_collection(name).run()?;
                Ok(written(0))
            }
            "stats" => Ok(documents_to_result(&[self.db.run_command(doc! { "dbStats": 1 }).run()?])),
            other => bail!("db.{other}() isn't supported"),
        }
    }
}

impl Database for Mongo {
    fn dialect(&self) -> Dialect {
        Dialect::Mongo
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let mut tables: Vec<TableInfo> = self
            .db
            .list_collections()
            .run()?
            .filter_map(|spec| spec.ok())
            .filter(|spec| !spec.name.starts_with("system."))
            .map(|spec| TableInfo {
                kind: if matches!(spec.collection_type, CollectionType::View) {
                    TableKind::View
                } else {
                    TableKind::Table
                },
                ..TableInfo::new(spec.name)
            })
            .collect();
        tables.sort_by(|a, b| (a.kind == TableKind::View, &a.name).cmp(&(b.kind == TableKind::View, &b.name)));
        Ok(tables)
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let docs = self
            .collection(&table.name)
            .find(Document::new())
            .limit(SAMPLE)
            .run()?
            .collect::<mongodb::error::Result<Vec<_>>>()?;
        Ok(field_names(&docs)
            .into_iter()
            .map(|name| {
                let mut types: Vec<&str> = Vec::new();
                let mut missing = false;
                for doc in &docs {
                    match doc.get(&name) {
                        Some(Bson::Null) | None => missing = true,
                        Some(v) if !types.contains(&type_name(v)) => types.push(type_name(v)),
                        Some(_) => {}
                    }
                }
                ColumnInfo {
                    primary_key: name == "_id",
                    data_type: types.join(" | "),
                    nullable: missing,
                    default: None,
                    comment: None,
                    name,
                    ..Default::default()
                }
            })
            .collect())
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let indexes = self
            .collection(&table.name)
            .list_indexes()
            .run()?
            .collect::<mongodb::error::Result<Vec<_>>>()?;
        Ok(indexes
            .into_iter()
            .map(|index| {
                let options = index.options.unwrap_or_default();
                let name = options.name.unwrap_or_default();
                IndexInfo {
                    primary: name == "_id_",
                    unique: name == "_id_" || options.unique.unwrap_or(false),
                    columns: index
                        .keys
                        .iter()
                        .map(|(field, order)| match order {
                            Bson::Int32(-1) | Bson::Int64(-1) => format!("{field} DESC"),
                            Bson::String(kind) => format!("{field} ({kind})"),
                            _ => field.clone(),
                        })
                        .collect(),
                    name,
                    ..Default::default()
                }
            })
            .collect())
    }

    fn execute(&self, text: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut last = QueryResult::default();
        for range in tm_sql::split(text, Dialect::Mongo) {
            last = self.run(&text[range])?;
        }
        last.elapsed = started.elapsed();
        Ok(last)
    }

    /// The grid's `updateOne`, `deleteOne` and `insertOne` calls, one by
    /// one. A document that is gone (or changed `_id`) stops the rest.
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let mut changed = 0;
        for (ix, statement) in statements.iter().enumerate() {
            let fail = |reason: String| {
                anyhow!("{statement}: {reason} ({ix} of {} changes had already been saved)", statements.len())
            };
            let said = |err: mongodb::error::Error| fail(said(&err));
            let (target, calls) = parse_statement(statement).map_err(|e| fail(e.to_string()))?;
            let (Target::Collection(name), [call]) = (target, calls.as_slice()) else {
                return Err(fail("not a single collection call".into()));
            };
            let coll = self.collection(&name);
            match call.name.as_str() {
                "updateOne" => {
                    let filter = required_doc(call, 0)?;
                    let update = required_doc(call, 1)?;
                    let result = coll.update_one(filter, update).run().map_err(said)?;
                    if result.matched_count == 0 {
                        return Err(fail("the document is no longer there".into()));
                    }
                }
                "deleteOne" => {
                    let result = coll.delete_one(required_doc(call, 0)?).run().map_err(said)?;
                    if result.deleted_count == 0 {
                        return Err(fail("the document is no longer there".into()));
                    }
                }
                "insertOne" => {
                    coll.insert_one(required_doc(call, 0)?).run().map_err(said)?;
                }
                other => return Err(fail(format!("{other} isn't a grid edit"))),
            }
            changed += 1;
        }
        Ok(changed)
    }

    /// Without a replica set MongoDB has no multi-document transactions.
    fn edits_are_atomic(&self) -> bool {
        false
    }

    fn databases(&self) -> Result<Vec<String>> {
        Ok(self
            .client
            .list_database_names()
            .run()?
            .into_iter()
            .filter(|name| !matches!(name.as_str(), "admin" | "local" | "config"))
            .collect())
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let stats = self
            .db
            .run_command(doc! { "collStats": &table.name })
            .run()
            .ok();
        let number = |key: &str| {
            stats.as_ref().and_then(|s| match s.get(key) {
                Some(Bson::Int32(n)) => Some(*n as u64),
                Some(Bson::Int64(n)) => Some(*n as u64),
                Some(Bson::Double(n)) => Some(*n as u64),
                _ => None,
            })
        };
        Ok(TableStats {
            rows: Some(match number("count") {
                Some(n) => n,
                None => self.count(table, None)?,
            }),
            estimated: false,
            size_bytes: number("totalSize").or_else(|| number("storageSize")),
            data_bytes: number("storageSize"),
            index_bytes: number("totalIndexSize"),
            more_sizes: number("avgObjSize").map(|n| vec![("Average document".into(), n)]).unwrap_or_default(),
            comment: None,
            extra: vec![],
        })
    }

    /// The query planner's choice for a `find`, `aggregate` or count.
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        let (target, calls) = parse_statement(statement)?;
        let Target::Collection(name) = target else {
            bail!("explain works on collection calls such as db.users.find({{…}})");
        };
        let first = &calls[0];
        let command = match first.name.as_str() {
            "find" | "findOne" => {
                let mut find = doc! { "find": &name, "filter": doc_arg(first, 0)? };
                for call in &calls[1..] {
                    match call.name.as_str() {
                        "sort" => find.insert("sort", doc_arg(call, 0)?),
                        "limit" => find.insert("limit", int_arg(call)?),
                        "skip" => find.insert("skip", int_arg(call)?),
                        _ => None,
                    };
                }
                find
            }
            "aggregate" => doc! { "aggregate": &name, "pipeline": pipeline(first)?, "cursor": {} },
            "countDocuments" => doc! { "count": &name, "query": doc_arg(first, 0)? },
            "distinct" => doc! { "distinct": &name, "key": first.args.first().cloned().unwrap_or(Bson::Null) },
            other => bail!("{other} can't be explained; try find or aggregate"),
        };
        let started = Instant::now();
        let plan = self.db.run_command(doc! { "explain": command, "verbosity": "queryPlanner" }).run()?;
        let text = serde_json::to_string_pretty(&Bson::Document(plan).into_relaxed_extjson())?;
        Ok(QueryResult {
            columns: vec!["plan".into()],
            rows: text.lines().map(|line| vec![Value::Text(line.to_string())]).collect(),
            affected: None,
            elapsed: started.elapsed(),
        })
    }

    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        let filter = parse_filter(filter)?;
        let coll = self.collection(&table.name);
        Ok(if filter.is_empty() {
            coll.estimated_document_count().run()?
        } else {
            coll.count_documents(filter).run()?
        })
    }

    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        let started = Instant::now();
        let coll = self.collection(&table.name);
        let mut find = coll
            .find(parse_filter(filter)?)
            .skip(offset as u64)
            .limit(limit as i64);
        if let Some((field, ascending)) = order_by {
            find = find.sort(doc! { field: if ascending { 1 } else { -1 } });
        }
        let docs = find.run()?.collect::<mongodb::error::Result<Vec<_>>>()?;
        let mut result = documents_to_result(&docs);
        result.elapsed = started.elapsed();
        Ok(result)
    }
}

/// What the server said, where `err` is a command or write it refused:
/// its words, and its code and code name.
pub fn server_error(err: &(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError> {
    let err = err.downcast_ref::<mongodb::error::Error>()?;
    let (code, name, message) = match err.kind.as_ref() {
        ErrorKind::Command(said) => (said.code, said.code_name.clone(), &said.message),
        ErrorKind::Write(WriteFailure::WriteError(said)) => (said.code, said.code_name.clone().unwrap_or_default(), &said.message),
        ErrorKind::Write(WriteFailure::WriteConcernError(said)) => (said.code, said.code_name.clone(), &said.message),
        _ => return None,
    };
    let code = if name.is_empty() { code.to_string() } else { format!("{code} {name}") };
    Some(tm_core::ServerError { code: Some(code), ..tm_core::ServerError::new(message.clone()) })
}

/// What went wrong, in plain words, where `err` is the driver's own error:
/// not its "Kind: …, labels: {}, source: None, server response: None".
pub fn plain_error(err: &(dyn std::error::Error + 'static)) -> Option<String> {
    let err = err.downcast_ref::<mongodb::error::Error>()?;
    Some(match err.kind.as_ref() {
        ErrorKind::Io(err) => err.to_string(),
        ErrorKind::ServerSelection { message, .. } => unreachable_servers(message),
        ErrorKind::Authentication { message, .. } => format!("Couldn't sign in: {message}"),
        kind => kind.to_string(),
    })
}

/// A driver error, said plainly: the server's words where it refused.
fn said(err: &mongodb::error::Error) -> String {
    server_error(err).map(|said| said.full_text()).or_else(|| plain_error(err)).unwrap_or_else(|| err.to_string())
}

/// Why no server could be picked, from the driver's account of the
/// topology: "Couldn't reach localhost:27017: Connection refused (os error
/// 61)", not the topology it describes.
fn unreachable_servers(message: &str) -> String {
    let reasons: Vec<String> = message
        .split("Address: ")
        .skip(1)
        .filter_map(|server| {
            let address = server.split(',').next()?.trim();
            let (_, error) = server.split_once("Error: Kind: ")?;
            let error = error.split(", labels:").next()?.trim();
            Some(format!("{address}: {}", error.trim_start_matches("I/O error: ")))
        })
        .collect();
    if reasons.is_empty() {
        message.split(". Topology:").next().unwrap_or(message).to_string()
    } else {
        format!("Couldn't reach {}", reasons.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::oid::ObjectId;

    #[test]
    fn unreachable_servers_say_why() {
        let message = "Server selection timeout: No available servers. Topology: { Type: Unknown, Set Name: None, \
            Max Set Version: None, Max Election ID: None, Servers: [ { Address: localhost:27017, Type: Unknown, \
            Error: Kind: I/O error: Connection refused (os error 61), labels: {} } ] }";
        assert_eq!(unreachable_servers(message), "Couldn't reach localhost:27017: Connection refused (os error 61)");
        let plain = "Server selection timeout: None of the available servers suitable for criteria. Topology: { }";
        assert_eq!(unreachable_servers(plain), "Server selection timeout: None of the available servers suitable for criteria");
        let io = mongodb::error::Error::from(ErrorKind::Io(std::sync::Arc::new(std::io::Error::other("Connection reset"))));
        assert!(io.to_string().starts_with("Kind: I/O error"), "{io}");
        assert_eq!(plain_error(&io).as_deref(), Some("Connection reset"));
    }

    #[test]
    fn parses_shell_calls() {
        let (target, calls) =
            parse_statement("db.users.find({ age: { $gt: 30 }, 'a.b': \"x\" }, {name: 1})\n  .sort({name: -1}).limit(5);")
                .unwrap();
        assert_eq!(target, Target::Collection("users".into()));
        assert_eq!(calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["find", "sort", "limit"]);
        assert_eq!(calls[0].args[0], Bson::Document(doc! { "age": { "$gt": 30 }, "a.b": "x" }));
        assert_eq!(calls[2].args, vec![Bson::Int32(5)]);

        let (target, _) = parse_statement("db.getCollection('my coll').countDocuments()").unwrap();
        assert_eq!(target, Target::Collection("my coll".into()));
        let (target, _) = parse_statement("db[\"a-b\"].find()").unwrap();
        assert_eq!(target, Target::Collection("a-b".into()));
        let (target, _) = parse_statement("db.system.views.find()").unwrap();
        assert_eq!(target, Target::Collection("system.views".into()));
        let (target, calls) = parse_statement("db.runCommand({ ping: 1 })").unwrap();
        assert_eq!((target, calls[0].name.as_str()), (Target::Db, "runCommand"));
        assert_eq!(parse_statement("show collections").unwrap().0, Target::Show("collections".into()));
        assert!(parse_statement("users.find()").is_err());
        assert!(parse_statement("db.users").is_err());
        assert!(parse_statement("db.users.find({)").is_err());
    }

    #[test]
    fn understands_shell_helpers() {
        let id = "64b7f0c2a1b2c3d4e5f60718";
        let args = parse_args(&format!(
            "{{ _id: ObjectId(\"{id}\"), at: ISODate('2026-01-02T03:04:05Z'), n: NumberLong(7), \
             d: new Date(0), s: 'ObjectId(\"not a call\")' }}"
        ))
        .unwrap();
        let Bson::Document(doc) = &args[0] else { panic!() };
        assert_eq!(doc.get_object_id("_id").unwrap(), ObjectId::parse_str(id).unwrap());
        assert_eq!(doc.get_datetime("at").unwrap().timestamp_millis(), 1_767_323_045_000);
        assert_eq!(doc.get_i64("n").unwrap(), 7);
        assert_eq!(doc.get_datetime("d").unwrap().timestamp_millis(), 0);
        assert_eq!(doc.get_str("s").unwrap(), "ObjectId(\"not a call\")");
        assert_eq!(parse_filter(Some("name: 'é'")).unwrap(), doc! { "name": "é" });
        let regex = parse_filter(Some(r"{ name: /^a\/[/]b/xi, n: 4 / 2 }"));
        assert!(regex.is_err(), "division isn't JSON");
        let doc = parse_filter(Some(r"{ name: /^a\/[/]b/xi }")).unwrap();
        let Some(Bson::RegularExpression(re)) = doc.get("name") else { panic!("{doc:?}") };
        assert_eq!((re.pattern.as_str(), re.options.as_str()), (r"^a\/[/]b", "ix"));
        assert!(parse_filter(Some("[1]")).is_err());
    }

    #[test]
    fn documents_become_rows() {
        let docs = vec![
            doc! { "name": "a", "_id": 1, "tags": ["x"], "at": mongodb::bson::DateTime::from_millis(0) },
            doc! { "_id": 2, "extra": { "k": true } },
        ];
        let result = documents_to_result(&docs);
        assert_eq!(result.columns, vec!["_id", "name", "tags", "at", "extra"]);
        assert_eq!(result.rows[0][..4], [Value::Int(1), Value::from("a"), Value::from("[\"x\"]"), Value::from("1970-01-01T00:00:00Z")]);
        assert_eq!(result.rows[1][1], Value::Null);
        assert_eq!(result.rows[1][4], Value::from("{\"k\":true}"));
    }

    #[test]
    fn builds_uris_without_saving_passwords() {
        let mut config = ConnectionConfig::new(tm_core::Driver::Mongo);
        config.host = "db.local".into();
        config.user = "me".into();
        config.password = "p@ss".into();
        assert_eq!(uri(&config), "mongodb://me:p%40ss@db.local:27017/?authSource=admin&serverSelectionTimeoutMS=10000");
        config.options.insert("auth_source".into(), "app".into());
        config.options.insert("tls".into(), "true".into());
        assert_eq!(uri(&config), "mongodb://me:p%40ss@db.local:27017/?authSource=app&tls=true&serverSelectionTimeoutMS=10000");
        let config = ConnectionConfig::from_url("mongodb+srv://me:pw@cluster0.x.net/app?retryWrites=true").unwrap();
        assert_eq!(uri(&config), "mongodb+srv://me:pw@cluster0.x.net/app?retryWrites=true&serverSelectionTimeoutMS=10000");
    }

    /// Runs when `TM_TEST_MONGO` holds a URI such as
    /// `mongodb://root:pw@127.0.0.1:27017/tm_test?authSource=admin`.
    #[test]
    fn round_trip_against_a_live_server() {
        let Ok(url) = std::env::var("TM_TEST_MONGO") else {
            return;
        };
        let db = Mongo::connect(&ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute("db.people.drop(); db.people_view.drop()").ok();
        let inserted = db
            .execute(
                "db.people.insertMany([
                   { _id: 1, name: 'Ada', age: 36, tags: ['math'] },
                   { _id: 2, name: 'Alan', age: 41 },
                   { _id: 3, name: 'Grace', age: 85, born: ISODate('1906-12-09T00:00:00Z') },
                 ])
                 db.people.createIndex({ name: 1 }, { unique: true })
                 db.createCollection('zzz')",
            )
            .unwrap();
        assert_eq!(inserted.affected, Some(0));
        db.execute("db.runCommand({ create: 'people_view', viewOn: 'people', pipeline: [] })").unwrap();

        let tables = db.tables().unwrap();
        let names: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
        assert_eq!(names, vec![("people", TableKind::Table), ("zzz", TableKind::Table), ("people_view", TableKind::View)]);
        let people = TableInfo::new("people");
        let columns = db.columns(&people).unwrap();
        assert_eq!(columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["_id", "name", "age", "tags", "born"]);
        assert!(columns[0].primary_key && columns[3].nullable);
        assert_eq!(columns[4].data_type, "date");
        let indexes = db.indexes(&people).unwrap();
        assert!(indexes[0].primary);
        assert!(indexes[1].unique && indexes[1].columns == ["name"]);

        assert_eq!(db.count(&people, None).unwrap(), 3);
        assert_eq!(db.count(&people, Some("{ age: { $gt: 40 } }")).unwrap(), 2);
        assert_eq!(db.count(&people, Some("name: /^a/i")).unwrap(), 2);
        let page = db.page(&people, Some("age: { $gt: 40 }"), Some(("age", false)), 1, 1).unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0][1], Value::from("Alan"));

        let found = db.execute("db.people.find({}, { name: 1 }).sort({ _id: -1 }).limit(2)").unwrap();
        assert_eq!(found.columns, vec!["_id", "name"]);
        assert_eq!(found.rows[0], vec![Value::Int(3), Value::from("Grace")]);
        let updated = db.execute("db.people.updateMany({ age: { $lt: 50 } }, { $inc: { age: 1 } })").unwrap();
        assert_eq!(updated.affected, Some(2));
        let grouped = db
            .execute("db.people.aggregate([{ $group: { _id: null, total: { $sum: '$age' } } }])")
            .unwrap();
        assert_eq!(grouped.rows[0][1], Value::Int(36 + 41 + 85 + 2));
        assert!(db.execute("db.people.insertOne({ _id: 1 })").is_err(), "duplicate key");
        assert_eq!(db.execute("db.people.deleteMany({ _id: { $gt: 1 } })").unwrap().affected, Some(2));

        // Grid edits, as tm-edit writes them.
        db.execute("db.people.insertOne({ _id: ObjectId('64a1f0c2e4b0a1b2c3d4e5f6'), name: 'Oid' })").unwrap();
        let changed = db
            .execute_in_transaction(&[
                "db.getCollection(\"people\").updateOne({_id: {$in: [ObjectId(\"64a1f0c2e4b0a1b2c3d4e5f6\"), \"64a1f0c2e4b0a1b2c3d4e5f6\"]}}, {$set: {\"name\": \"Oid 2\", \"at\": ISODate(\"2026-01-01T00:00:00Z\")}, $unset: {\"age\": \"\"}})".into(),
                "db.getCollection(\"people\").insertOne({\"name\": \"New\"})".into(),
            ])
            .unwrap();
        assert_eq!(changed, 2);
        let oid = db.execute("db.people.find({ name: 'Oid 2' })").unwrap();
        assert_eq!(oid.rows.len(), 1);
        let gone = db.execute_in_transaction(&["db.getCollection(\"people\").deleteOne({_id: 999})".into()]);
        assert!(gone.unwrap_err().to_string().contains("no longer there"));
        assert!(!db.edits_are_atomic());
        let stats = db.stats(&people).unwrap();
        assert_eq!(stats.rows, Some(3));
        assert!(stats.size_bytes.is_some());
        assert!(db.databases().unwrap().iter().any(|d| d == "tm_test"));
        let plan = db.explain("db.people.find({ name: 'New' }).limit(1)").unwrap();
        assert!(plan.rows.iter().any(|r| r[0].to_string().contains("winningPlan")));
        db.execute("db.people_view.drop(); db.people.drop(); db.zzz.drop()").unwrap();
    }
}
