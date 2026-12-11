//! Prompts: tasks an agent's user can pick (as slash commands, say) that
//! set the agent to work on a connection with the tools. And completions
//! for their arguments and the resource templates': the saved names.

use serde_json::{Map, Value, json};

use crate::{http::State, resources, tools};

struct Prompt {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    /// Name, description, required.
    arguments: &'static [(&'static str, &'static str, bool)],
}

const CONNECTION: (&str, &str, bool) = ("connection", "A connection saved in TableMinus.", true);

const PROMPTS: [Prompt; 4] = [
    Prompt {
        name: "explore_database",
        title: "Explore a database",
        description: "What a connection's tables hold and how they relate, from its schema and a few small reads.",
        arguments: &[CONNECTION],
    },
    Prompt {
        name: "answer_question",
        title: "Answer a question from the data",
        description: "Write and run a read-only query that answers a question, then give the answer and the query.",
        arguments: &[CONNECTION, ("question", "What to find out.", true)],
    },
    Prompt {
        name: "optimize_query",
        title: "Make a query faster",
        description: "Why a query is slow, from its plan and the tables' indexes, and a faster query or an index.",
        arguments: &[CONNECTION, ("sql", "The query.", true)],
    },
    Prompt {
        name: "build_dashboard",
        title: "Build a metrics board",
        description: "A board of the figures and charts worth watching in a connection's data, for the user to keep open.",
        arguments: &[CONNECTION, ("focus", "What to watch, such as sales or signups; what matters most when not given.", false)],
    },
];

/// Values offered for one argument, at most.
const COMPLETIONS: usize = 100;

/// `prompts/list`.
pub(crate) fn list() -> Value {
    let prompts: Vec<Value> = PROMPTS
        .iter()
        .map(|p| {
            let arguments: Vec<Value> = p
                .arguments
                .iter()
                .map(|(name, description, required)| json!({ "name": name, "description": description, "required": required }))
                .collect();
            json!({ "name": p.name, "title": p.title, "description": p.description, "arguments": arguments })
        })
        .collect();
    json!({ "prompts": prompts })
}

/// `prompts/get`: the prompt as a user message, its arguments filled in.
pub(crate) fn get(state: &State, params: &Value) -> Result<Value, (i64, String)> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
    let prompt = PROMPTS.iter().find(|p| p.name == name).ok_or_else(|| (-32602, format!("Unknown prompt: {name}")))?;
    let empty = Map::new();
    let given = params.get("arguments").and_then(Value::as_object).unwrap_or(&empty);
    let argument = |key: &str| given.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
    for (key, _, required) in prompt.arguments {
        if *required && argument(key).is_none() {
            return Err((-32602, format!("The {} prompt needs its {key} argument", prompt.name)));
        }
    }
    let connections = state.host.connections();
    let named = argument("connection").unwrap_or_default();
    let config = tools::find_connection(&connections, named)
        .ok_or_else(|| (-32602, format!("No connection is named \"{named}\". Saved: {}.", tools::names(&connections))))?;
    let (connection, engine) = (config.name.as_str(), config.driver.label());
    let schema = format!("tableminus://connection/{}/schema", resources::encode(connection));
    let text = match prompt.name {
        "explore_database" => format!(
            "Explore the \"{connection}\" database ({engine}) in TableMinus. Read its schema (the resource {schema}, \
             or list_tables and describe_table), then say what it holds: the main tables and what each is for, how \
             they relate through their keys, and anything odd, such as tables with no primary key or columns that \
             look like foreign keys without one. Use run_query only for small reads (counts, a few rows with a \
             LIMIT), and change nothing."
        ),
        "answer_question" => format!(
            "Answer this from the \"{connection}\" database ({engine}) in TableMinus:\n\n{}\n\nLearn the tables you \
             need with list_tables and describe_table, then write one read-only query in {engine}'s dialect and run \
             it with run_query, with a LIMIT if it could return many rows. Give the answer, then the query you ran.",
            argument("question").unwrap_or_default()
        ),
        "build_dashboard" => format!(
            "Build a metrics board in TableMinus for the \"{connection}\" database ({engine}){}. Learn its schema \
             (the resource {schema}, or list_tables and describe_table), look at a few rows with run_query to see what \
             the data is like, and check list_boards so you don't repeat what is there. Then pick five to eight \
             things worth watching: totals and counts as scoreboards, how something changes over time as a line or \
             bar chart, how a whole splits up as a pie, and the latest or largest rows as a table. Add each with \
             add_metric, all on one new board named for what it shows, each with a short title. Every query must \
             only read and be quick to run again: aggregate, and LIMIT a table's rows. Change nothing in the \
             database. Then say what you put on the board.",
            argument("focus").map(|focus| format!(", about {focus}")).unwrap_or_default()
        ),
        _ => format!(
            "This query on the \"{connection}\" database ({engine}) in TableMinus is slow:\n\n```sql\n{}\n```\n\n\
             Describe the tables it reads with describe_table, looking at their indexes, and run EXPLAIN on it with \
             run_query (not EXPLAIN ANALYZE, which runs it). Say why it is slow, then give a faster query or the \
             CREATE INDEX statement that would help; don't run statements that change anything.",
            argument("sql").unwrap_or_default()
        ),
    };
    Ok(json!({
        "description": prompt.description,
        "messages": [{ "role": "user", "content": { "type": "text", "text": text } }],
    }))
}

/// `completion/complete`: saved names for a `connection` argument, those
/// starting with what's typed first.
pub(crate) fn complete(state: &State, params: &Value) -> Value {
    let argument = params.get("argument").unwrap_or(&Value::Null);
    let name = argument.get("name").and_then(Value::as_str).unwrap_or_default();
    let typed = argument.get("value").and_then(Value::as_str).unwrap_or_default().to_lowercase();
    let mut values: Vec<String> = Vec::new();
    if name == "connection" {
        let names: Vec<String> = state.host.connections().into_iter().map(|c| c.name).collect();
        let starts = names.iter().filter(|n| n.to_lowercase().starts_with(&typed));
        let contains = names.iter().filter(|n| !n.to_lowercase().starts_with(&typed) && n.to_lowercase().contains(&typed));
        values = starts.chain(contains).cloned().collect();
    }
    let total = values.len();
    values.truncate(COMPLETIONS);
    json!({ "completion": { "values": values, "total": total, "hasMore": total > COMPLETIONS } })
}
