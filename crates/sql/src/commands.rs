//! The two editor languages that aren't SQL: Redis commands (one per line)
//! and MongoDB shell calls (`db.users.find({ age: { $gt: 30 } })`).

use crate::Segment;

/// One Redis command per line; blank lines and `#` / `//` comments don't count.
pub(crate) fn redis_segments(text: &str) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let end = start + line.trim_end_matches(['\n', '\r']).len();
        let code = text[start..end].trim();
        segments.push(Segment {
            span: start..end,
            has_code: !code.is_empty() && !code.starts_with('#') && !code.starts_with("//"),
        });
        start += line.len();
    }
    if text.is_empty() || text.ends_with('\n') {
        segments.push(Segment {
            span: text.len()..text.len(),
            has_code: false,
        });
    }
    segments
}

/// Mongo statements end at `;`, or at a line break outside brackets when the
/// next line doesn't continue the call chain with `.`.
pub(crate) fn mongo_segments(text: &str) -> Vec<Segment> {
    let bytes = text.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0;
    let mut has_code = false;
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = text[i + 2..].find("*/").map(|e| i + 2 + e + 2).unwrap_or(bytes.len());
                continue;
            }
            quote @ (b'"' | b'\'' | b'`') => {
                has_code = true;
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => {
                has_code = true;
                depth += 1;
            }
            b')' | b']' | b'}' => {
                has_code = true;
                depth -= 1;
            }
            b';' if depth <= 0 => {
                segments.push(Segment {
                    span: start..i,
                    has_code,
                });
                start = i + 1;
                has_code = false;
                depth = 0;
            }
            b'\n' if depth <= 0 && has_code => {
                let continues = text[i + 1..].trim_start().starts_with('.');
                if !continues {
                    segments.push(Segment {
                        span: start..i,
                        has_code,
                    });
                    start = i + 1;
                    has_code = false;
                    depth = 0;
                }
            }
            b if b.is_ascii_whitespace() => {}
            _ => has_code = true,
        }
        i += 1;
    }
    segments.push(Segment {
        span: start..text.len(),
        has_code,
    });
    segments
}

/// Redis commands that only read.
pub const REDIS_READS: &[&str] = &[
    "BITCOUNT", "BITPOS", "DBSIZE", "DUMP", "ECHO", "EXISTS", "GEODIST", "GEOHASH", "GEOPOS",
    "GEOSEARCH", "GET", "GETBIT", "GETRANGE", "HEXISTS", "HGET", "HGETALL", "HKEYS", "HLEN", "HMGET",
    "HRANDFIELD", "HSCAN", "HSTRLEN", "HVALS", "INFO", "KEYS", "LASTSAVE", "LCS", "LINDEX", "LLEN",
    "LPOS", "LRANGE", "MEMORY", "MGET", "OBJECT", "PFCOUNT", "PING", "PTTL", "RANDOMKEY", "SCAN",
    "SCARD", "SDIFF", "SINTER", "SINTERCARD", "SISMEMBER", "SMEMBERS", "SMISMEMBER", "SRANDMEMBER",
    "SSCAN", "STRLEN", "SUNION", "TIME", "TTL", "TYPE", "XINFO", "XLEN", "XPENDING", "XRANGE",
    "XREAD", "XREVRANGE", "ZCARD", "ZCOUNT", "ZLEXCOUNT", "ZMSCORE", "ZRANDMEMBER", "ZRANGE",
    "ZRANGEBYLEX", "ZRANGEBYSCORE", "ZRANK", "ZREVRANGE", "ZREVRANGEBYSCORE", "ZREVRANK", "ZSCAN",
    "ZSCORE", "JSON.GET", "JSON.MGET", "JSON.TYPE", "JSON.STRLEN", "JSON.ARRLEN", "JSON.OBJKEYS",
];

/// Redis commands offered by autocomplete (reads and the common writes).
pub const REDIS_COMMANDS: &[&str] = &[
    "APPEND", "BITCOUNT", "BLPOP", "BRPOP", "COPY", "DBSIZE", "DECR", "DECRBY", "DEL", "ECHO",
    "EXISTS", "EXPIRE", "EXPIREAT", "FLUSHDB", "GET", "GETDEL", "GETEX", "GETRANGE", "GETSET",
    "HDEL", "HEXISTS", "HGET", "HGETALL", "HINCRBY", "HKEYS", "HLEN", "HMGET", "HSCAN", "HSET",
    "HSETNX", "HVALS", "INCR", "INCRBY", "INCRBYFLOAT", "INFO", "KEYS", "LINDEX", "LINSERT", "LLEN",
    "LMOVE", "LPOP", "LPUSH", "LRANGE", "LREM", "LSET", "LTRIM", "MGET", "MSET", "PERSIST",
    "PEXPIRE", "PFADD", "PFCOUNT", "PING", "PTTL", "PUBLISH", "RANDOMKEY", "RENAME", "RENAMENX",
    "RPOP", "RPUSH", "SADD", "SCAN", "SCARD", "SDIFF", "SET", "SETEX", "SETNX", "SINTER",
    "SISMEMBER", "SMEMBERS", "SMOVE", "SPOP", "SRANDMEMBER", "SREM", "SSCAN", "STRLEN", "SUNION",
    "TIME", "TOUCH", "TTL", "TYPE", "UNLINK", "XADD", "XDEL", "XLEN", "XRANGE", "XREVRANGE", "XTRIM",
    "ZADD", "ZCARD", "ZCOUNT", "ZINCRBY", "ZRANGE", "ZRANGEBYSCORE", "ZRANK", "ZREM", "ZREVRANGE",
    "ZSCAN", "ZSCORE",
];

/// Mongo collection methods offered after `db.collection.`.
pub const MONGO_METHODS: &[&str] = &[
    "aggregate", "countDocuments", "deleteMany", "deleteOne", "distinct", "drop",
    "estimatedDocumentCount", "find", "findOne", "getIndexes", "insertMany", "insertOne",
    "replaceOne", "updateMany", "updateOne",
];

/// Mongo methods that only read.
const MONGO_READS: &[&str] = &[
    "find", "findOne", "aggregate", "countDocuments", "estimatedDocumentCount", "distinct",
    "getIndexes", "count", "getCollectionNames", "stats",
];

/// Query and pipeline operators offered after `$`.
pub const MONGO_OPERATORS: &[&str] = &[
    "$and", "$or", "$nor", "$not", "$eq", "$ne", "$gt", "$gte", "$lt", "$lte", "$in", "$nin",
    "$exists", "$type", "$regex", "$options", "$elemMatch", "$size", "$all", "$expr", "$text",
    "$set", "$unset", "$inc", "$push", "$pull", "$addToSet", "$rename", "$match", "$group",
    "$project", "$sort", "$limit", "$skip", "$lookup", "$unwind", "$count", "$sum", "$avg", "$min",
    "$max", "$first", "$last", "$addFields", "$facet", "$out", "$merge",
];

pub(crate) fn redis_is_read_only(command: &str) -> bool {
    let mut words = command.split_whitespace().map(str::to_ascii_uppercase);
    match words.next().as_deref() {
        None => true,
        Some("CONFIG") | Some("CLIENT") | Some("CLUSTER") => {
            matches!(words.next().as_deref(), Some("GET" | "INFO" | "LIST" | "NODES" | "GETNAME"))
        }
        Some(word) => REDIS_READS.contains(&word),
    }
}

pub(crate) fn mongo_is_read_only(statement: &str) -> bool {
    let compact: String = statement.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.starts_with("show") || compact.is_empty() {
        return true;
    }
    // `db.name.method(` or `db.getCollection("x").method(`: find the first call
    // made on a collection.
    let Some(rest) = compact.strip_prefix("db.") else {
        return false;
    };
    let rest = match rest.strip_prefix("getCollection(") {
        Some(after) => after.split_once(").").map(|(_, r)| r).unwrap_or(""),
        None => rest,
    };
    let mut parts = rest.splitn(2, '(');
    let path = parts.next().unwrap_or_default();
    let method = path.rsplit('.').next().unwrap_or_default();
    if !MONGO_READS.contains(&method) {
        return false;
    }
    // Pipelines with $out or $merge write.
    !(method == "aggregate" && (compact.contains("$out") || compact.contains("$merge")))
}

#[cfg(test)]
mod tests {
    use crate::{is_read_only, split, statement_at};
    use tm_core::Dialect;

    fn texts(text: &str, dialect: Dialect) -> Vec<&str> {
        split(text, dialect).into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn redis_runs_one_command_per_line() {
        let text = "SET a 1\n\n# comment\nGET a\r\n  HGETALL user:1  ";
        assert_eq!(texts(text, Dialect::Redis), vec!["SET a 1", "GET a", "HGETALL user:1"]);
        let at = text.find("GET a").unwrap() + 2;
        assert_eq!(&text[statement_at(text, at, Dialect::Redis).unwrap()], "GET a");
        assert!(is_read_only("GET a\nhgetall x\nCONFIG GET maxmemory", Dialect::Redis));
        assert!(!is_read_only("GET a\nDEL a", Dialect::Redis));
        assert!(!is_read_only("CONFIG SET maxmemory 1", Dialect::Redis));
    }

    #[test]
    fn mongo_statements_end_at_semicolons_or_complete_lines() {
        let text = "db.users.find({\n  age: { $gt: 30 }\n})\n  .sort({ name: 1 })\ndb.orders.countDocuments({}); db.x.drop()\n// note\n";
        assert_eq!(
            texts(text, Dialect::Mongo),
            vec![
                "db.users.find({\n  age: { $gt: 30 }\n})\n  .sort({ name: 1 })",
                "db.orders.countDocuments({})",
                "db.x.drop()",
            ]
        );
        // A `;` or newline inside a string doesn't split.
        assert_eq!(texts("db.a.find({n: 'x;\\'y'})", Dialect::Mongo).len(), 1);
    }

    #[test]
    fn mongo_read_only() {
        assert!(is_read_only("db.users.find({})\ndb.users.aggregate([{ $match: {} }])", Dialect::Mongo));
        assert!(is_read_only("db.getCollection('my coll').countDocuments()", Dialect::Mongo));
        assert!(is_read_only("show collections", Dialect::Mongo));
        assert!(!is_read_only("db.users.deleteMany({})", Dialect::Mongo));
        assert!(!is_read_only("db.users.aggregate([{ $out: 'copy' }])", Dialect::Mongo));
    }
}
