//! Plugs `tm_sql::complete` into the editor's completion menu.

use std::{cell::RefCell, ops::Range, rc::Rc, sync::Arc};

use anyhow::Result;
use gpui_kit::{
    component::input::{CompletionProvider, Rope, RopeExt as _},
    *,
};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, CompletionTriggerKind,
    TextEdit,
};
use tm_core::Dialect;
use tm_sql::{SchemaTable, Statements, SuggestionKind};

/// The connection's tables and columns, filled in the background after
/// connecting and shared by every SQL tab.
pub type SharedSchema = Rc<RefCell<Arc<Vec<SchemaTable>>>>;

pub struct SqlCompletions {
    pub schema: SharedSchema,
    pub dialect: Dialect,
    /// What the last suggestions learnt of the script, so that a key typed
    /// in a long one doesn't read all of it again.
    pub statements: RefCell<Statements>,
}

impl CompletionProvider for SqlCompletions {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        context: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let sql = text.to_string();
        // A space opens the menu only where a table or a join condition
        // comes next, or in a quoted name.
        let typed_space = context.trigger_kind != CompletionTriggerKind::INVOKED
            && sql[..offset.min(sql.len())].ends_with(' ');
        if typed_space && !tm_sql::opens_on_space(&sql, offset, self.dialect) {
            return Task::ready(Ok(CompletionResponse::Array(vec![])));
        }
        let schema = self.schema.borrow().clone();
        let complete = match context.trigger_kind {
            CompletionTriggerKind::INVOKED => tm_sql::complete_invoked,
            _ => tm_sql::complete,
        };
        let completions = complete(&mut self.statements.borrow_mut(), &sql, offset, &schema, self.dialect);
        let range = lsp_types::Range {
            start: text.offset_to_position(completions.replace.start),
            end: text.offset_to_position(completions.replace.end),
        };
        let typed = sql[completions.typed].to_string();
        let items = completions
            .items
            .into_iter()
            .enumerate()
            .map(|(ix, item)| CompletionItem {
                label: item.label,
                kind: Some(match item.kind {
                    SuggestionKind::Column => CompletionItemKind::FIELD,
                    SuggestionKind::Table => CompletionItemKind::STRUCT,
                    SuggestionKind::View => CompletionItemKind::INTERFACE,
                    SuggestionKind::Keyword => CompletionItemKind::KEYWORD,
                    SuggestionKind::Join => CompletionItemKind::SNIPPET,
                }),
                detail: item.detail,
                // Keep tm_sql's order: statement columns first.
                sort_text: Some(format!("{ix:04}")),
                filter_text: Some(typed.clone()),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range,
                    new_text: item.insert,
                })),
                ..Default::default()
            })
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    /// Typing part of a word, a `.`, a name's opening quote, or a space
    /// (which opens the menu after FROM and JOIN) asks for suggestions.
    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        !new_text.is_empty()
            && new_text.chars().count() == 1
            && new_text
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ' ') || tm_sql::opens_name(c, self.dialect))
    }
}

/// The part of a suggestion that matched what was typed, as `tm_sql` matched
/// it: its start, a word in it, or wherever it holds it.
pub fn highlight(query: &str, item: &CompletionItem) -> Vec<Range<usize>> {
    let typed = item.filter_text.as_deref().unwrap_or(query);
    tm_sql::fit(&item.label, typed).map(|(_, bytes)| bytes).filter(|bytes| !bytes.is_empty()).into_iter().collect()
}
