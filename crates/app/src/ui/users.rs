//! The Users tab, as TablePlus's User Management: the server's accounts on
//! the left; on the right the one selected, its name and password, and its
//! privileges scope by scope (the server, each database, each schema).
//! Save shows the statements that make the changes before running them.

use std::{collections::BTreeSet, sync::Arc};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, IndexPath, Sizable as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState},
        select::{Select, SelectEvent, SelectState},
        spinner::Spinner,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Database, Dialect};
use tm_schema::{Account, Privileges, Scope};

use super::{
    sql_dialog,
    toast::{Toast, ToastExt as _},
};

pub struct UsersTab {
    focus_handle: FocusHandle,
    db: Arc<dyn Database>,
    accounts: Vec<Account>,
    /// The account shown; `None` while a new one is being made.
    selected: Option<usize>,
    name: Entity<InputState>,
    host: Entity<InputState>,
    password: Entity<InputState>,
    scopes: Vec<Scope>,
    scope_select: Entity<SelectState<Vec<SharedString>>>,
    /// The scope whose privileges show.
    scope: usize,
    /// What the account holds on the server, and with the edits.
    before: Privileges,
    after: Privileges,
    loading: bool,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for UsersTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl UsersTab {
    pub fn new(db: Arc<dyn Database>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let host = cx.new(|cx| InputState::new(window, cx).placeholder("% for any host"));
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let scope_select = cx.new(|cx| SelectState::new(Vec::<SharedString>::new(), None, window, cx));
        let mut subscriptions: Vec<Subscription> = [&name, &host, &password]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |_, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                })
            })
            .collect();
        subscriptions.push(cx.subscribe_in(
            &scope_select,
            window,
            |this, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if let SelectEvent::Confirm(Some(_)) = event
                    && let Some(ix) = select.read(cx).selected_index(cx)
                {
                    this.scope = ix.row;
                    cx.notify();
                }
            },
        ));
        let mut tab = Self {
            focus_handle: cx.focus_handle(),
            db,
            accounts: Vec::new(),
            selected: None,
            name,
            host,
            password,
            scopes: Vec::new(),
            scope_select,
            scope: 0,
            before: Privileges::new(),
            after: Privileges::new(),
            loading: true,
            error: None,
            _subscriptions: subscriptions,
        };
        tab.load(None, window, cx);
        tab
    }

    fn dialect(&self) -> Dialect {
        self.db.dialect()
    }

    /// The accounts and scopes again, then `show` (else the account shown,
    /// else the first).
    pub fn load(&mut self, show: Option<Account>, window: &mut Window, cx: &mut Context<Self>) {
        let show = show.or_else(|| self.selected.and_then(|ix| self.accounts.get(ix).cloned()));
        self.loading = true;
        let db = self.db.clone();
        let task = cx.background_spawn(async move {
            Ok::<_, tm_schema::SchemaError>((tm_schema::list_accounts(db.as_ref())?, tm_schema::privilege_scopes(db.as_ref())?))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok((accounts, scopes)) => {
                        let d = this.dialect();
                        let labels: Vec<SharedString> = scopes.iter().map(|scope| scope.label(d).into()).collect();
                        let at = this.scopes.get(this.scope).and_then(|scope| scopes.iter().position(|s| s == scope));
                        this.scope = at.unwrap_or(0);
                        let row = Some(IndexPath::default().row(this.scope));
                        this.scope_select.update(cx, |select, cx| {
                            select.set_items(labels, window, cx);
                            select.set_selected_index(row, window, cx);
                        });
                        this.scopes = scopes;
                        let ix = show.and_then(|account| accounts.iter().position(|a| *a == account));
                        this.accounts = accounts;
                        match ix.or((!this.accounts.is_empty()).then_some(0)) {
                            Some(ix) => this.show(ix, window, cx),
                            None => this.new_account(window, cx),
                        }
                    }
                    Err(err) => this.error = Some(err.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The account at `ix`, its privileges read from the server.
    fn show(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account) = self.accounts.get(ix).cloned() else {
            return;
        };
        self.selected = Some(ix);
        self.error = None;
        self.fill(&account, "Unchanged", window, cx);
        self.loading = true;
        let db = self.db.clone();
        let task = cx.background_spawn(async move { tm_schema::read_privileges(db.as_ref(), &account) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                // Another account may have been chosen meanwhile.
                if this.selected != Some(ix) {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(held) => {
                        this.before = held.clone();
                        this.after = held;
                    }
                    Err(err) => this.error = Some(err.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn fill(&mut self, account: &Account, password: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (name, host) = (account.name.clone(), account.host.clone());
        self.name.update(cx, |input, cx| input.set_value(name, window, cx));
        self.host.update(cx, |input, cx| input.set_value(host, window, cx));
        self.password.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(password.to_string(), window, cx);
        });
    }

    /// A blank form for a new account: a PostgreSQL role that logs in, a
    /// MySQL user from any host.
    fn new_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let d = self.dialect();
        self.selected = None;
        self.error = None;
        self.loading = false;
        let host = if d == Dialect::Mysql { "%" } else { "" };
        self.fill(&Account { name: String::new(), host: host.into() }, "None", window, cx);
        self.before = tm_schema::new_account(d);
        self.after = self.before.clone();
        if d == Dialect::Postgres {
            self.after.entry(Scope::Global).or_default().insert("LOGIN".into());
        }
        self.name.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn account(&self, cx: &App) -> Account {
        let host = match self.dialect() {
            Dialect::Mysql => self.host.read(cx).value().trim().to_string(),
            _ => String::new(),
        };
        Account { name: self.name.read(cx).value().trim().to_string(), host }
    }

    /// The statements that make the form's changes, in order.
    fn changes(&self, cx: &App) -> Result<Vec<String>, String> {
        let d = self.dialect();
        let account = self.account(cx);
        let password = self.password.read(cx).value().to_string();
        let mut statements = Vec::new();
        match self.selected.and_then(|ix| self.accounts.get(ix)) {
            None => statements.push(tm_schema::create_account(d, &account, &password).map_err(|e| e.to_string())?),
            Some(current) => {
                if *current != account {
                    statements.push(tm_schema::rename_account(d, current, &account).map_err(|e| e.to_string())?);
                }
                if !password.is_empty() {
                    statements.push(tm_schema::set_password(d, &account, &password));
                }
            }
        }
        let none = BTreeSet::new();
        let scopes: BTreeSet<&Scope> = self.before.keys().chain(self.after.keys()).collect();
        for scope in scopes {
            let (before, after) = (self.before.get(scope).unwrap_or(&none), self.after.get(scope).unwrap_or(&none));
            statements.extend(tm_schema::grant_changes(d, &account, scope, before, after));
        }
        Ok(statements)
    }

    fn toggle(&mut self, privilege: &str, on: bool, cx: &mut Context<Self>) {
        let Some(scope) = self.scopes.get(self.scope).cloned() else {
            return;
        };
        let held = self.after.entry(scope).or_default();
        if on {
            held.insert(privilege.to_string());
        } else {
            held.remove(privilege);
        }
        cx.notify();
    }

    /// Every privilege of the scope shown, or none.
    fn set_all(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(scope) = self.scopes.get(self.scope).cloned() else {
            return;
        };
        let offered = tm_schema::privileges_of(self.dialect(), &scope);
        let held = self.after.entry(scope).or_default();
        for privilege in offered {
            if on {
                held.insert(privilege.to_string());
            } else {
                held.remove(privilege);
            }
        }
        cx.notify();
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected {
            Some(ix) => self.show(ix, window, cx),
            None if !self.accounts.is_empty() => self.show(0, window, cx),
            None => self.new_account(window, cx),
        }
    }

    /// Run the changes after showing them, passwords starred out.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let statements = match self.changes(cx) {
            Ok(statements) if statements.is_empty() => return,
            Ok(statements) => statements,
            Err(err) => return window.push_toast(Toast::error(err), cx),
        };
        let account = self.account(cx);
        let shown: Vec<String> = statements.iter().map(|s| tm_core::redact_passwords(s)).collect();
        let (title, ok) = match self.selected {
            Some(_) => (format!("Save the changes to {}?", account.label()), "Save"),
            None => (format!("Create the user {}?", account.label()), "Create"),
        };
        self.run(title, ok, false, statements, &shown, Some(account), window, cx);
    }

    fn drop_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account) = self.selected.and_then(|ix| self.accounts.get(ix)).cloned() else {
            return;
        };
        let statements = vec![tm_schema::drop_account(self.dialect(), &account)];
        let title = format!("Drop the user {}?", account.label());
        let shown = statements.clone();
        self.run(title, "Drop", true, statements, &shown, None, window, cx);
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        title: String,
        ok: &'static str,
        danger: bool,
        statements: Vec<String>,
        shown: &[String],
        then_show: Option<Account>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (db, weak) = (self.db.clone(), cx.entity().downgrade());
        let d = self.dialect();
        sql_dialog::confirm(window, cx, title, None, shown, d, ok, danger, move |window, cx| {
            let (db, statements, weak, then_show) = (db.clone(), statements.clone(), weak.clone(), then_show.clone());
            let task = cx.background_spawn(async move { sql_dialog::run_batch(db.as_ref(), &statements) });
            window
                .spawn(cx, async move |cx| {
                    let result = task.await;
                    weak.update_in(cx, |this, window, cx| {
                        let done = result.is_ok();
                        match result {
                            Ok(_) => {
                                let done = match ok {
                                    "Drop" => "Dropped",
                                    "Create" => "Created",
                                    _ => "Saved",
                                };
                                window.push_toast(Toast::success(done), cx)
                            }
                            Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
                        }
                        // A drop moves to the first account.
                        if done && then_show.is_none() {
                            this.selected = None;
                        }
                        this.load(then_show.clone(), window, cx);
                    })
                    .ok();
                })
                .detach();
        });
    }

    fn render_accounts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(px(220.))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .id("accounts")
                    .flex_1()
                    .overflow_y_scroll()
                    .p_1()
                    .children(self.accounts.iter().enumerate().map(|(ix, account)| {
                        let chosen = self.selected == Some(ix);
                        h_flex()
                            .id(("account", ix))
                            .h(px(28.))
                            .px_2()
                            .gap_2()
                            .rounded(px(4.))
                            .text_sm()
                            .cursor_pointer()
                            .when(chosen, |d| d.bg(cx.theme().accent))
                            .when(!chosen, |d| d.hover(|d| d.bg(cx.theme().list_hover)))
                            .child(
                                gpui_kit::component::Icon::new(IconName::User)
                                    .small()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(div().flex_1().overflow_hidden().whitespace_nowrap().text_ellipsis().child(account.name.clone()))
                            .when(!account.host.is_empty(), |d| {
                                d.child(div().text_xs().text_color(cx.theme().muted_foreground).child(account.host.clone()))
                            })
                            .on_click(cx.listener(move |this, _, window, cx| this.show(ix, window, cx)))
                    }))
                    .when(self.selected.is_none() && !self.loading, |d| {
                        d.child(
                            h_flex()
                                .h(px(28.))
                                .px_2()
                                .gap_2()
                                .rounded(px(4.))
                                .text_sm()
                                .bg(cx.theme().accent)
                                .child(
                                    gpui_kit::component::Icon::new(IconName::UserPlus)
                                        .small()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child("New user"),
                        )
                    }),
            )
            .child(
                h_flex()
                    .h(px(super::chrome::STRIP_HEIGHT))
                    .flex_shrink_0()
                    .px_1()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().title_bar)
                    .child(
                        Button::new("new-user")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("New User")
                            .on_click(cx.listener(|this, _, window, cx| this.new_account(window, cx))),
                    )
                    .child(
                        Button::new("drop-user")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Minus)
                            .tooltip("Drop User…")
                            .disabled(self.selected.is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.drop_account(window, cx))),
                    ),
            )
    }
}

fn field(label: &'static str, input: impl IntoElement, cx: &App) -> impl IntoElement {
    h_flex()
        .gap_3()
        .child(div().w(px(96.)).flex_shrink_0().text_sm().text_color(cx.theme().muted_foreground).child(label))
        .child(div().w(px(320.)).child(input))
}

impl Render for UsersTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let d = self.dialect();
        let changes = self.changes(cx);
        let changed = changes.as_ref().is_ok_and(|c| !c.is_empty());
        let creating = self.selected.is_none();
        let scope = self.scopes.get(self.scope).cloned();
        let held = scope.as_ref().and_then(|s| self.after.get(s)).cloned().unwrap_or_default();
        let offered = scope.as_ref().map(|s| tm_schema::privileges_of(d, s)).unwrap_or_default();
        let status = match (&self.error, self.loading) {
            (Some(error), _) => Some(error.clone()),
            (None, false) if changed => {
                let n = changes.as_ref().map_or(0, |c| c.len());
                Some(format!("{n} statement{} to run", super::plural(n)))
            }
            _ => None,
        };
        h_flex()
            .id("users")
            .track_focus(&self.focus_handle)
            .size_full()
            .child(self.render_accounts(cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .child(
                        v_flex()
                            .id("user-form")
                            .flex_1()
                            .overflow_y_scroll()
                            .p_4()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(if creating { "New User" } else { "User" }),
                            )
                            .child(field("Name", Input::new(&self.name).small(), cx))
                            .when(d == Dialect::Mysql, |f| f.child(field("Host", Input::new(&self.host).small(), cx)))
                            .child(field("Password", Input::new(&self.password).small().mask_toggle(), cx))
                            .child(
                                h_flex()
                                    .pt_3()
                                    .gap_3()
                                    .child(
                                        div()
                                            .w(px(96.))
                                            .flex_shrink_0()
                                            .text_sm()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Privileges"),
                                    )
                                    .child(div().w(px(320.)).child(Select::new(&self.scope_select).small().menu_max_h(px(320.))))
                                    .child(
                                        Button::new("all")
                                            .ghost()
                                            .small()
                                            .label("Select All")
                                            .on_click(cx.listener(|this, _, _, cx| this.set_all(true, cx))),
                                    )
                                    .child(
                                        Button::new("none")
                                            .ghost()
                                            .small()
                                            .label("None")
                                            .on_click(cx.listener(|this, _, _, cx| this.set_all(false, cx))),
                                    )
                                    .when(self.loading, |d| d.child(Spinner::new().small())),
                            )
                            .child(
                                div()
                                    .pl(px(96. + 12.))
                                    .flex()
                                    .flex_wrap()
                                    .gap_y_2()
                                    .children(offered.into_iter().enumerate().map(|(ix, privilege)| {
                                        let on = held.contains(privilege);
                                        div().w(px(220.)).child(
                                            Checkbox::new(("privilege", ix))
                                                .small()
                                                .label(privilege)
                                                .checked(on)
                                                .disabled(self.loading)
                                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                                    this.toggle(privilege, *checked, cx)
                                                })),
                                        )
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .h(px(super::chrome::STRIP_HEIGHT))
                            .flex_shrink_0()
                            .px_2()
                            .gap_2()
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().title_bar)
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_color(match self.error {
                                        Some(_) => cx.theme().danger,
                                        None => cx.theme().muted_foreground,
                                    })
                                    .children(status),
                            )
                            .child(
                                Button::new("discard")
                                    .small()
                                    .label("Discard")
                                    .disabled(!changed && !creating)
                                    .on_click(cx.listener(|this, _, window, cx| this.discard(window, cx))),
                            )
                            .child(
                                Button::new("save")
                                    .small()
                                    .primary()
                                    .label(if creating { "Create" } else { "Save" })
                                    .disabled(!changed || self.loading)
                                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                            ),
                    ),
            )
    }
}
