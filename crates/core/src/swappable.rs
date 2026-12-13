//! A connection that can be replaced under everything holding it, so that
//! reconnecting leaves open tabs, dialogs and agents as they are.

use std::sync::{Arc, RwLock};

use anyhow::Result;

use crate::{
    ColumnInfo, Database, TableColumns, Dialect, ForeignKey, IndexInfo, ObjectInfo, QueryResult, TableInfo, TableStats,
    TableStructure, TriggerInfo, Value,
};

pub struct Swappable {
    db: RwLock<Arc<dyn Database>>,
}

impl Swappable {
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self { db: RwLock::new(db) }
    }

    /// The connection in use now.
    pub fn current(&self) -> Arc<dyn Database> {
        self.db.read().unwrap().clone()
    }

    /// Use `db` from now on. Requests already running finish on the old
    /// connection, which closes after the last of them.
    pub fn replace(&self, db: Arc<dyn Database>) {
        *self.db.write().unwrap() = db;
    }
}

impl Database for Swappable {
    fn dialect(&self) -> Dialect {
        self.current().dialect()
    }
    fn tables(&self) -> Result<Vec<TableInfo>> {
        self.current().tables()
    }
    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        self.current().columns(table)
    }
    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        self.current().all_columns()
    }
    fn all_foreign_keys(&self) -> Result<Option<Vec<(TableInfo, ForeignKey)>>> {
        self.current().all_foreign_keys()
    }
    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        self.current().indexes(table)
    }
    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        self.current().foreign_keys(table)
    }
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        self.current().ddl(table)
    }
    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        self.current().triggers(table)
    }
    fn structure(&self, table: &TableInfo) -> Result<TableStructure> {
        self.current().structure(table)
    }
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        self.current().stats(table)
    }
    fn table_options(&self, table: &TableInfo) -> Result<crate::TableOptions> {
        self.current().table_options(table)
    }
    fn table_choices(&self) -> Result<crate::TableChoices> {
        self.current().table_choices()
    }
    fn databases(&self) -> Result<Vec<String>> {
        self.current().databases()
    }
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        self.current().objects()
    }
    fn schemas(&self) -> Result<Vec<String>> {
        self.current().schemas()
    }
    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        self.current().object_definition(object)
    }
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        self.current().explain(statement)
    }
    fn execute(&self, sql: &str) -> Result<QueryResult> {
        self.current().execute(sql)
    }
    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        self.current().execute_limited(sql, limit)
    }
    fn stream(&self, sql: &str, size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        self.current().stream(sql, size, batch)
    }
    fn copy_in(&self, statement: &str, data: &[u8]) -> Result<u64> {
        self.current().copy_in(statement, data)
    }
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        self.current().execute_in_transaction(statements)
    }
    fn can_edit(&self) -> bool {
        self.current().can_edit()
    }
    fn edits_are_atomic(&self) -> bool {
        self.current().edits_are_atomic()
    }
    fn cancel(&self) -> Result<()> {
        self.current().cancel()
    }
    fn estimated_rows(&self, table: &TableInfo) -> Result<Option<u64>> {
        self.current().estimated_rows(table)
    }
    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        self.current().count(table, filter)
    }
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        self.current().page(table, filter, order_by, limit, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Answers(&'static str);
    impl Database for Answers {
        fn dialect(&self) -> Dialect {
            Dialect::Sqlite
        }
        fn tables(&self) -> Result<Vec<TableInfo>> {
            Ok(vec![TableInfo::new(self.0)])
        }
        fn columns(&self, _: &TableInfo) -> Result<Vec<ColumnInfo>> {
            Ok(vec![])
        }
        fn execute(&self, _: &str) -> Result<QueryResult> {
            Ok(QueryResult::default())
        }
        fn execute_in_transaction(&self, _: &[String]) -> Result<u64> {
            Ok(0)
        }
    }

    #[test]
    fn holders_use_the_new_connection() {
        let swappable = Arc::new(Swappable::new(Arc::new(Answers("old"))));
        let held: Arc<dyn Database> = swappable.clone();
        assert_eq!(held.tables().unwrap()[0].name, "old");
        swappable.replace(Arc::new(Answers("new")));
        assert_eq!(held.tables().unwrap()[0].name, "new");
    }
}
