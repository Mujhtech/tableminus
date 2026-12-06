//! A foreign key's value, chosen from the rows of the table it references:
//! each row by its key and a column that says what it is (a name, a title),
//! in a picker that searches both.

use std::{rc::Rc, sync::Arc};

use gpui_kit::{assets::IconName, *};
use tm_core::{Database, TableInfo, Value};

use super::{
    picker::{self, PickItem},
    toast::{Toast, ToastExt as _},
};

/// Rows read for the picker; typing searches these.
const LIMIT: usize = 1000;

/// Where a foreign key column's values come from.
pub struct Lookup {
    pub db: Arc<dyn Database>,
    pub table: TableInfo,
    pub column: String,
}

impl std::fmt::Debug for Lookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Lookup({}.{})", self.table.display_name(), self.column)
    }
}

impl PartialEq for Lookup {
    fn eq(&self, other: &Self) -> bool {
        self.table == other.table && self.column == other.column
    }
}

/// Read the referenced rows, then let the user pick one; `pick` gets its
/// key.
pub fn open(lookup: Rc<Lookup>, pick: impl Fn(Value, &mut Window, &mut App) + 'static, window: &mut Window, cx: &mut App) {
    let (db, table, column) = (lookup.db.clone(), lookup.table.clone(), lookup.column.clone());
    let task = cx.background_spawn(async move { db.page(&table, None, Some((&column, true)), LIMIT, 0) });
    let name = lookup.table.display_name();
    let column = lookup.column.clone();
    window
        .spawn(cx, async move |cx| {
            let result = task.await;
            cx.update(|window, cx| match result {
                Ok(page) => {
                    let Some(key) = page.columns.iter().position(|c| *c == column) else {
                        window.push_toast(Toast::error(format!("{name} has no column {column}")), cx);
                        return;
                    };
                    let label = label_column(&page.columns, &page.rows, key);
                    let items = page
                        .rows
                        .iter()
                        .map(|row| PickItem {
                            label: row[key].to_string(),
                            detail: label.map(|ix| row[ix].to_string()).filter(|s| !s.is_empty()),
                            hint: None,
                            icon: IconName::Link,
                        })
                        .collect();
                    let keys: Vec<Value> = page.rows.into_iter().map(|mut row| row.swap_remove(key)).collect();
                    let placeholder: &'static str = Box::leak(format!("Choose a row of {name}…").into_boxed_str());
                    picker::open(placeholder, items, Rc::new(move |ix, window, cx| pick(keys[ix].clone(), window, cx)), window, cx);
                }
                Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
            })
            .ok();
        })
        .detach();
}

/// The column that best says what a row is: one named like a name or a
/// title, else the first other column holding text.
fn label_column(columns: &[String], rows: &[Vec<Value>], key: usize) -> Option<usize> {
    const NAMES: [&str; 10] =
        ["name", "title", "label", "display_name", "full_name", "username", "email", "code", "slug", "description"];
    let named = NAMES.iter().find_map(|wanted| {
        columns.iter().position(|c| c.eq_ignore_ascii_case(wanted)).filter(|&ix| ix != key)
    });
    named
        .or_else(|| columns.iter().position(|c| c.to_ascii_lowercase().ends_with("name")).filter(|&ix| ix != key))
        .or_else(|| {
            (0..columns.len())
                .filter(|&ix| ix != key)
                .find(|&ix| rows.iter().take(20).any(|row| matches!(row[ix], Value::Text(_))))
        })
}

#[cfg(test)]
mod tests {
    use super::label_column;
    use tm_core::Value;

    #[test]
    fn a_row_is_named_by_its_name_or_first_text() {
        let columns = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let row = vec![vec![Value::Int(1), Value::from("x"), Value::from("Ada")]];
        assert_eq!(label_column(&columns(&["id", "sku", "name"]), &row, 0), Some(2));
        assert_eq!(label_column(&columns(&["id", "sku", "company_name"]), &row, 0), Some(2));
        assert_eq!(label_column(&columns(&["id", "sku", "note"]), &row, 0), Some(1));
        assert_eq!(label_column(&columns(&["id"]), &[vec![Value::Int(1)]], 0), None);
    }
}
