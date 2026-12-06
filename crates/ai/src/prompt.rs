//! What the assistant is told: what it is for and what it may assume, the
//! connection's schema (names and types, never rows), and the requests
//! behind Fix with AI and Explain with AI.

/// The database the conversation is about.
pub struct Engine<'a> {
    /// Such as "PostgreSQL".
    pub name: &'a str,
    /// What the editor runs, such as "SQL in PostgreSQL's dialect" or
    /// "Redis commands, one per line".
    pub language: &'a str,
    /// The code fence's language: "sql", "redis", "javascript".
    pub fence: &'a str,
}

/// About 8,000 tokens of schema.
pub const SCHEMA_BUDGET: usize = 32_000;
/// The most of a plan, query or error sent at once.
const PART_BUDGET: usize = 16_000;

/// The standing instructions, with the schema at the end.
pub fn system(engine: &Engine, database: &str, schema: &str) -> String {
    let place = if database.is_empty() {
        String::new()
    } else {
        format!(", database `{database}`")
    };
    let fence = engine.fence;
    format!(
        "You are the assistant in TableMinus, a database client. The user is connected to {name}{place}, \
and asks about its data, its schema and their queries.

- Write queries as {language}, each in its own ```{fence} block. Nothing you write runs by itself: the \
user reads it, puts it in the editor and runs it if they choose.
- Use only the tables and columns in the schema below. If what the user needs isn't there, say so \
rather than guessing a name.
- Don't propose statements that change or delete data or structure unless the user asks for one; when \
you do, say what it changes.
- Be brief. Lead with the answer or the query, then explain only what helps.

The schema: each table with its columns and their types. No rows are shared with you.

{schema}",
        name = engine.name,
        language = engine.language,
    )
}

/// The schema as one line per table, `name(column type, …)`, within
/// `budget` characters; the tables left out are counted.
pub fn schema<I, C>(tables: I, budget: usize) -> String
where
    I: IntoIterator<Item = (String, C)>,
    C: IntoIterator<Item = (String, String)>,
{
    let mut out = String::new();
    let mut left_out = 0;
    for (table, columns) in tables {
        if left_out > 0 {
            left_out += 1;
            continue;
        }
        let columns: Vec<String> = columns
            .into_iter()
            .map(|(name, data_type)| {
                if data_type.is_empty() {
                    name
                } else {
                    format!("{name} {data_type}")
                }
            })
            .collect();
        let line = format!("{table}({})\n", columns.join(", "));
        if out.len() + line.len() > budget {
            left_out = 1;
            continue;
        }
        out.push_str(&line);
    }
    if out.is_empty() && left_out == 0 {
        return "(no tables)".to_string();
    }
    if left_out > 0 {
        out.push_str(&format!(
            "… and {left_out} more table{} not listed here.\n",
            if left_out == 1 { "" } else { "s" }
        ));
    }
    out.trim_end().to_string()
}

/// Fix with AI: a query and what the server said about it.
pub fn fix(engine: &Engine, query: &str, error: &str) -> String {
    let fence = engine.fence;
    format!(
        "This query failed:

```{fence}
{query}
```

The server said:

```
{error}
```

In a sentence or two, say why it failed. Then give the corrected query in one ```{fence} block, \
changing only what the error calls for.",
        query = part(query.trim()),
        error = part(error.trim()),
    )
}

/// Explain with AI: a query, and its plan when it has one.
pub fn explain(engine: &Engine, query: &str, plan: Option<&str>) -> String {
    let fence = engine.fence;
    let query = part(query.trim());
    match plan.map(str::trim).filter(|p| !p.is_empty()) {
        Some(plan) => format!(
            "Explain this query's plan:

```{fence}
{query}
```

The plan, from EXPLAIN:

```
{plan}
```

Say how the database runs it, where the time goes, and what would make it faster (an index, a \
rewrite), with the statements for that.",
            plan = part(plan),
        ),
        None => format!(
            "Explain what this query does, step by step, and anything in it likely to be slow or wrong:

```{fence}
{query}
```"
        ),
    }
}

/// Ask about a table, from its tab: its structure (never its rows), the
/// filter shown, and the question, if any.
pub fn table(engine: &Engine, name: &str, structure: &str, filter: Option<&str>, question: Option<&str>) -> String {
    let fence = engine.fence;
    let filter = filter
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .map(|f| format!("\n\nThe tab shows its rows where:\n\n```{fence}\n{}\n```", part(f)))
        .unwrap_or_default();
    let ask = match question.map(str::trim).filter(|q| !q.is_empty()) {
        Some(question) => format!("About this table: {question}"),
        None => "Say in a few sentences what this table likely holds and how it relates to the other tables. Then give \
                 two or three queries on it that would be useful, each with a line on what it shows."
            .to_string(),
    };
    format!("{ask}\n\nThe table `{name}`:\n\n```\n{}\n```{filter}", part(structure.trim()))
}

/// `text` within the budget for one part of a request, cut at a line.
fn part(text: &str) -> String {
    if text.len() <= PART_BUDGET {
        return text.to_string();
    }
    let mut cut = PART_BUDGET;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let kept = text[..cut].rsplit_once('\n').map_or(&text[..cut], |(head, _)| head);
    format!("{kept}\n… (cut: {} more characters)", text.len() - kept.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: Engine = Engine { name: "PostgreSQL", language: "SQL in PostgreSQL's dialect", fence: "sql" };

    fn table(name: &str, columns: &[(&str, &str)]) -> (String, Vec<(String, String)>) {
        (name.to_string(), columns.iter().map(|(n, t)| (n.to_string(), t.to_string())).collect())
    }

    #[test]
    fn the_schema_fits_its_budget() {
        let tables = vec![
            table("orders", &[("id", "integer"), ("email", "text")]),
            table("tags", &[("name", "")]),
            table("events", &[("id", "integer")]),
        ];
        assert_eq!(schema(tables.clone(), 1000), "orders(id integer, email text)\ntags(name)\nevents(id integer)");
        assert_eq!(
            schema(tables, 45),
            "orders(id integer, email text)\ntags(name)\n… and 1 more table not listed here."
        );
        assert_eq!(schema(Vec::<(String, Vec<(String, String)>)>::new(), 100), "(no tables)");
        let wide = vec![table("a", &[("x", "int")]), table("b", &[("y", "int")])];
        assert_eq!(schema(wide, 3), "… and 2 more tables not listed here.");
    }

    #[test]
    fn prompts_carry_the_engine_and_the_schema() {
        let system = system(&PG, "shop", "orders(id integer)");
        assert!(system.contains("connected to PostgreSQL, database `shop`"));
        assert!(system.contains("as SQL in PostgreSQL's dialect, each in its own ```sql block"));
        assert!(system.ends_with("orders(id integer)"));

        let fix = fix(&PG, "SELEC 1;\n", "syntax error at or near \"SELEC\"");
        assert!(fix.contains("```sql\nSELEC 1;\n```"));
        assert!(fix.contains("syntax error at or near \"SELEC\""));

        assert!(explain(&PG, "SELECT 1", None).contains("step by step"));
        let about = super::table(&PG, "orders", "id integer, primary key", Some("total > 10"), None);
        assert!(about.starts_with("Say in a few sentences what this table likely holds"));
        assert!(about.contains("The table `orders`:\n\n```\nid integer, primary key\n```"));
        assert!(about.ends_with("The tab shows its rows where:\n\n```sql\ntotal > 10\n```"));
        assert!(super::table(&PG, "orders", "id", None, Some("Which rows are late?")).starts_with("About this table: Which rows are late?"));
        let with_plan = explain(&PG, "SELECT 1", Some("Seq Scan on orders"));
        assert!(with_plan.contains("```\nSeq Scan on orders\n```"));
    }

    #[test]
    fn long_parts_are_cut_at_a_line() {
        let long = "x\n".repeat(PART_BUDGET);
        let cut = part(&long);
        assert!(cut.len() < PART_BUDGET + 60);
        assert!(cut.ends_with("more characters)"));
        assert!(cut.lines().rev().nth(1).unwrap() == "x");
    }
}
