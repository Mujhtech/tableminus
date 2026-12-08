//! PostgreSQL enum types: their definition opens in a query tab with the
//! statements that change one, ready to uncomment.

use tm_core::{Dialect, TableInfo};

/// The statements that change the enum type `name` in `schema`, commented
/// out, to follow its definition.
pub fn enum_type_edits(schema: Option<&str>, name: &str) -> String {
    let name = Dialect::Postgres.qualified(&TableInfo { schema: schema.map(str::to_string), ..TableInfo::new(name) });
    format!(
        "\n\n-- Change it with one of these. PostgreSQL can't drop a value: make a new type for that.\n\
         -- ALTER TYPE {name} ADD VALUE 'new_value';\n\
         -- ALTER TYPE {name} ADD VALUE 'new_value' BEFORE 'existing_value';\n\
         -- ALTER TYPE {name} RENAME VALUE 'old_value' TO 'new_value';\n\
         -- ALTER TYPE {name} RENAME TO new_name;\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_name_the_type() {
        let edits = enum_type_edits(Some("shop"), "mood");
        assert!(edits.contains("-- ALTER TYPE \"shop\".\"mood\" ADD VALUE 'new_value';\n"));
        assert!(edits.lines().filter(|l| !l.is_empty()).all(|l| l.starts_with("-- ")));
    }
}
