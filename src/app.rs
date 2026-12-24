//! TUI state and input. Rendering lives in `ui.rs`; this file owns the data, cursors, modals and
//! every action a key can trigger. Each action that changes data runs as a traced `action`.

use std::{
    sync::mpsc::{self, Receiver},
    time::Duration,
};

use color_eyre::eyre::{Result, eyre};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tracing::{debug, info, instrument, warn};

use crate::{
    Paths,
    db::{Account, Category, Db, Rule, SyncRun, Txn},
    report::{self, Month},
    rules, sync, telemetry,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Inbox,
    Spending,
    CashFlow,
    Budgets,
    NetWorth,
    Rules,
    Flow,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Inbox,
        Tab::Spending,
        Tab::CashFlow,
        Tab::Budgets,
        Tab::NetWorth,
        Tab::Rules,
        Tab::Flow,
    ];
    pub fn title(self) -> &'static str {
        match self {
            Tab::Inbox => "Inbox",
            Tab::Spending => "Spending",
            Tab::CashFlow => "Cash flow",
            Tab::Budgets => "Budgets",
            Tab::NetWorth => "Net worth",
            Tab::Rules => "Rules",
            Tab::Flow => "Flow",
        }
    }
}

/// Everything loaded from SQLite. Reloaded after any write; the data set is small enough that
/// recomputing views from it on each change is cheap.
#[derive(Default)]
pub struct Data {
    pub accounts: Vec<Account>,
    pub txns: Vec<Txn>,
    pub categories: Vec<Category>,
    pub rules: Vec<Rule>,
    pub budgets: Vec<(i64, i64)>,
    pub last_sync: Option<SyncRun>,
}

pub enum Modal {
    Help,
    /// Pick (or create) a category for a transaction. `filter` narrows the list as you type.
    PickCategory {
        txn_id: i64,
        description: String,
        suggestion: String,
        filter: String,
        sel: usize,
    },
    /// Free text: a rule pattern or a budget amount.
    Input {
        kind: InputKind,
        text: String,
        error: Option<String>,
    },
}

pub enum InputKind {
    RulePattern { category_id: i64, category: String },
    Budget { category_id: i64, category: String },
}

pub struct App {
    pub paths: Paths,
    pub db: Db,
    pub data: Data,
    pub tab: Tab,
    pub month: Month,
    pub modal: Option<Modal>,
    pub message: Option<String>,
    pub status: telemetry::StatusSink,
    pub flow: flowmap::FlowView,
    /// A running sync or backfill; yields its summary line.
    pub syncing: Option<Receiver<Result<String, String>>>,
    pub quit: bool,
    // cursors
    pub inbox_sel: usize,
    /// 0 categories, 1 transactions, 2 detail
    pub spend_focus: usize,
    pub spend_cat_sel: usize,
    pub spend_txn_sel: usize,
    pub flow_sel: usize,
    pub budget_sel: usize,
    pub nw_sel: usize,
    pub rule_sel: usize,
    /// First visible row of each scrolled list, by pane, kept between frames so lists scroll
    /// with `flowmap::scroll`'s margin. A RefCell so the picker can update it while the modal
    /// is borrowed.
    pub offsets: std::cell::RefCell<std::collections::HashMap<&'static str, usize>>,
}

/// Months shown in the cash-flow table and bar chart.
pub const CASH_FLOW_MONTHS: usize = 12;

impl App {
    pub fn new(paths: Paths, tel: &telemetry::Telemetry) -> Result<Self> {
        let db = Db::open(&paths.db)?;
        let mut app = Self {
            paths,
            db,
            data: Data::default(),
            tab: Tab::Inbox,
            month: Month::now(),
            modal: None,
            message: None,
            status: tel.status.clone(),
            flow: flowmap::FlowView::new(tel.flow.clone()),
            syncing: None,
            quit: false,
            inbox_sel: 0,
            spend_focus: 0,
            spend_cat_sel: 0,
            spend_txn_sel: 0,
            flow_sel: CASH_FLOW_MONTHS - 1,
            budget_sel: 0,
            nw_sel: 0,
            rule_sel: 0,
            offsets: Default::default(),
        };
        app.reload()?;
        Ok(app)
    }

    #[instrument(skip(self), err)]
    pub fn reload(&mut self) -> Result<()> {
        self.data = Data {
            accounts: self.db.accounts()?,
            txns: self.db.all_transactions()?,
            categories: self.db.categories()?,
            rules: self.db.rules()?,
            budgets: self.db.budgets()?,
            last_sync: self.db.last_sync()?,
        };
        debug!(
            accounts = self.data.accounts.len(),
            txns = self.data.txns.len(),
            rules = self.data.rules.len(),
            "reloaded data"
        );
        self.clamp();
        Ok(())
    }

    // ---- derived view data (shared by ui.rs and the actions) ----

    pub fn inbox(&self) -> Vec<&Txn> {
        self.data
            .txns
            .iter()
            .filter(|t| t.category_id.is_none())
            .collect()
    }

    /// The month's spending categories, then its categorised transfers (`transfer: true`).
    pub fn spend_categories(&self) -> Vec<report::CategoryTotal> {
        let mut v = report::spending_by_category(&self.data.txns, self.month);
        v.extend(report::transfers_by_category(&self.data.txns, self.month));
        v
    }

    pub fn spend_txns(&self) -> Vec<&Txn> {
        let cats = self.spend_categories();
        match cats.get(self.spend_cat_sel) {
            Some(c) => {
                let class = if c.transfer {
                    report::Class::Transfer
                } else {
                    report::Class::Spending
                };
                report::txns_in(&self.data.txns, self.month, c.category_id, class)
            }
            None => vec![],
        }
    }

    pub fn cash_flow(&self) -> Vec<(Month, report::MonthFlow)> {
        report::cash_flow(&self.data.txns, &Month::now().trailing(CASH_FLOW_MONTHS))
    }

    pub fn budget_rows(&self) -> Vec<report::BudgetRow> {
        report::budget_rows(
            &self.data.txns,
            &self.data.categories,
            &self.data.budgets,
            self.month,
        )
    }

    pub fn rule_matches(&self) -> Vec<&Txn> {
        let Some(rule) = self.data.rules.get(self.rule_sel) else {
            return vec![];
        };
        let compiled = rules::compile(vec![rule.clone()]);
        let Some(c) = compiled.first() else {
            return vec![];
        };
        self.data
            .txns
            .iter()
            .filter(|t| c.re.is_match(&t.match_text()))
            .collect()
    }

    /// The transaction the current tab points at, if it has one.
    fn selected_txn(&self) -> Option<&Txn> {
        match self.tab {
            Tab::Inbox => self.inbox().get(self.inbox_sel).copied(),
            Tab::Spending if self.spend_focus >= 1 => {
                self.spend_txns().get(self.spend_txn_sel).copied()
            }
            Tab::Rules => None,
            _ => None,
        }
    }

    fn clamp(&mut self) {
        let clamp = |sel: &mut usize, len: usize| *sel = (*sel).min(len.saturating_sub(1));
        let n = self.inbox().len();
        clamp(&mut self.inbox_sel, n);
        let n = self.spend_categories().len();
        clamp(&mut self.spend_cat_sel, n);
        let n = self.spend_txns().len();
        clamp(&mut self.spend_txn_sel, n);
        clamp(&mut self.flow_sel, CASH_FLOW_MONTHS);
        let n = self.budget_rows().len();
        clamp(&mut self.budget_sel, n);
        let n = self.data.accounts.len();
        clamp(&mut self.nw_sel, n);
        let n = self.data.rules.len();
        clamp(&mut self.rule_sel, n);
    }

    // ---- input ----

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.modal.is_some() {
            self.on_modal_key(key);
            return;
        }
        // The flow view consumes its own keys first; it returns false for ours (digits, q, s, ?).
        if self.tab == Tab::Flow && self.flow.handle_key(key) {
            return;
        }
        self.message = None;
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Char(c @ '1'..='7') => {
                self.tab = Tab::ALL[(c as u8 - b'1') as usize];
                debug!(tab = self.tab.title(), "switched tab");
            }
            KeyCode::Char('s') => self.start_sync(false),
            KeyCode::Char('S') => self.start_sync(true),
            KeyCode::Char('[') => self.shift_month(false),
            KeyCode::Char(']') => self.shift_month(true),
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('e') => self.move_sel(-1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('n') => self.move_sel(1),
            KeyCode::PageUp => self.move_sel(-10),
            KeyCode::PageDown => self.move_sel(10),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => self.move_focus(-1),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('i') | KeyCode::Tab => {
                self.move_focus(1)
            }
            KeyCode::Char('c') => self.open_picker(),
            KeyCode::Char('u') => self.clear_category(),
            KeyCode::Char('t') => self.toggle_transfer(),
            KeyCode::Char('b') if self.tab == Tab::Budgets => self.open_budget_input(),
            KeyCode::Char('d') if self.tab == Tab::Rules => self.delete_rule(),
            KeyCode::Char('+') if self.tab == Tab::Rules => self.move_rule(true),
            KeyCode::Char('-') if self.tab == Tab::Rules => self.move_rule(false),
            _ => {}
        }
    }

    fn shift_month(&mut self, forward: bool) {
        if matches!(self.tab, Tab::Spending | Tab::Budgets) {
            self.month = if forward {
                self.month.next()
            } else {
                self.month.prev()
            };
            self.spend_cat_sel = 0;
            self.spend_txn_sel = 0;
            self.budget_sel = 0;
            self.clamp();
        }
    }

    fn move_sel(&mut self, delta: isize) {
        let step = |sel: &mut usize, len: usize| {
            if len == 0 {
                *sel = 0;
            } else {
                *sel = (*sel as isize + delta).clamp(0, len as isize - 1) as usize;
            }
        };
        match self.tab {
            Tab::Inbox => {
                let n = self.inbox().len();
                step(&mut self.inbox_sel, n)
            }
            Tab::Spending => {
                if self.spend_focus == 0 {
                    let n = self.spend_categories().len();
                    step(&mut self.spend_cat_sel, n);
                    self.spend_txn_sel = 0;
                } else {
                    let n = self.spend_txns().len();
                    step(&mut self.spend_txn_sel, n)
                }
            }
            Tab::CashFlow => step(&mut self.flow_sel, CASH_FLOW_MONTHS),
            Tab::Budgets => {
                let n = self.budget_rows().len();
                step(&mut self.budget_sel, n)
            }
            Tab::NetWorth => {
                let n = self.data.accounts.len();
                step(&mut self.nw_sel, n)
            }
            Tab::Rules => {
                let n = self.data.rules.len();
                step(&mut self.rule_sel, n)
            }
            Tab::Flow => {}
        }
    }

    fn move_focus(&mut self, delta: isize) {
        if self.tab == Tab::Spending {
            self.spend_focus = (self.spend_focus as isize + delta).clamp(0, 2) as usize;
        }
    }

    // ---- actions ----

    fn report<T>(&mut self, what: &str, r: Result<T>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                warn!(action = what, error = %format!("{e:#}"), "action failed");
                self.message = Some(format!("{what} failed: {e:#}"));
                None
            }
        }
    }

    /// Sync (or backfill) on a worker thread with its own connection; the TUI stays responsive.
    fn start_sync(&mut self, backfill: bool) {
        if self.syncing.is_some() {
            self.message = Some("a sync or backfill is already running".into());
            return;
        }
        let provider = match crate::load_provider(&self.paths) {
            Ok(p) => p,
            Err(e) => {
                self.message = Some(format!("{e:#}"));
                return;
            }
        };
        let db_path = self.paths.db.clone();
        let (tx, rx) = mpsc::channel();
        let trace_id = telemetry::new_trace_id();
        let name = if backfill { "backfill" } else { "sync" };
        info!(%trace_id, kind = name, "starting from the TUI on a worker thread");
        std::thread::spawn(move || {
            let result = telemetry::action(name, Some(trace_id), |trace_id| {
                let db = Db::open(&db_path)?;
                if backfill {
                    sync::backfill(&db, &provider, trace_id, None).map(|(b, o)| b.summary(&o))
                } else {
                    sync::run(&db, &provider, trace_id).map(|o| format!("synced: {}", o.summary()))
                }
            });
            let _ = tx.send(result.map_err(|e| format!("{name} failed: {e:#}")));
        });
        self.syncing = Some(rx);
        self.message = Some(format!("{name}…"));
    }

    /// Called every tick: pick up a finished sync or backfill.
    pub fn poll_sync(&mut self) {
        let Some(rx) = &self.syncing else { return };
        let Ok(result) = rx.try_recv() else { return };
        self.syncing = None;
        self.message = Some(match result {
            Ok(s) | Err(s) => s,
        });
        let r = self.reload();
        self.report("reload", r);
    }

    fn open_picker(&mut self) {
        let Some(t) = self.selected_txn() else {
            self.message = Some("no transaction selected".into());
            return;
        };
        let suggestion = rules::suggest_pattern_for(t);
        self.modal = Some(Modal::PickCategory {
            txn_id: t.id,
            description: t.description.clone(),
            suggestion,
            filter: String::new(),
            sel: 0,
        });
    }

    /// Categories matching the picker filter, plus "create <filter>" when nothing matches exactly.
    pub fn picker_options(&self, filter: &str) -> Vec<(Option<i64>, String)> {
        let f = filter.to_lowercase();
        let mut v: Vec<(Option<i64>, String)> = self
            .data
            .categories
            .iter()
            .filter(|c| f.is_empty() || c.name.to_lowercase().contains(&f))
            .map(|c| (Some(c.id), c.name.clone()))
            .collect();
        if !filter.trim().is_empty()
            && !self
                .data
                .categories
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(filter.trim()))
        {
            v.push((None, filter.trim().to_string()));
        }
        v
    }

    fn pick_category(&mut self, txn_id: i64, suggestion: String, choice: (Option<i64>, String)) {
        let r = telemetry::action("categorise", None, |_| -> Result<(i64, String)> {
            let id = match choice.0 {
                Some(id) => id,
                None => {
                    info!(name = %choice.1, "creating category because the picker filter matched none");
                    self.db.add_category(&choice.1)?
                }
            };
            self.db.set_category(txn_id, Some(id), "manual")?;
            info!(txn_id, category = %choice.1, "categorised by hand");
            Ok((id, choice.1.clone()))
        });
        if let Some((category_id, category)) = self.report("categorise", r) {
            let _ = self.reload();
            let flagged = self.data.txns.iter().any(|t| t.id == txn_id && t.transfer);
            if flagged && !crate::db::is_transfer_category(&category) {
                debug!(txn_id, %category, "transaction keeps its transfer flag, which wins over a non-transfer category");
                self.message = Some(format!(
                    "{category} set; still a transfer by its flag (t unmarks it)"
                ));
            }
            // Offer a rule for this payee; Esc declines.
            self.modal = Some(Modal::Input {
                kind: InputKind::RulePattern {
                    category_id,
                    category,
                },
                text: suggestion,
                error: None,
            });
        }
    }

    fn clear_category(&mut self) {
        let Some(t) = self.selected_txn().map(|t| t.id) else {
            return;
        };
        let r = telemetry::action("uncategorise", None, |_| -> Result<rules::ApplyStats> {
            self.db.set_category(t, None, "manual")?;
            // Back under rule ownership: a matching rule may claim it straight away.
            rules::apply(&self.db)
        });
        if self.report("uncategorise", r).is_some() {
            let _ = self.reload();
        }
    }

    fn toggle_transfer(&mut self) {
        let Some((id, now, by_cat)) = self.selected_txn().map(|t| {
            (
                t.id,
                t.transfer,
                t.transfer_by_category().then(|| t.category.clone()),
            )
        }) else {
            return;
        };
        if let Some(Some(category)) = by_cat {
            debug!(txn_id = id, %category, "not toggling the flag because the category makes it a transfer");
            self.message = Some(format!(
                "transfer by its category {category} (u clears the category)"
            ));
            return;
        };
        let r = telemetry::action("toggle_transfer", None, |_| {
            self.db.set_transfer(id, !now, "manual")
        });
        if self.report("toggle transfer", r).is_some() {
            self.message = Some(if now {
                "unmarked as transfer".into()
            } else {
                "marked as transfer".into()
            });
            let _ = self.reload();
        }
    }

    fn open_budget_input(&mut self) {
        let Some(row) = self.budget_rows().get(self.budget_sel).cloned() else {
            return;
        };
        let text = row
            .limit_cents
            .map(crate::money::format_cents)
            .unwrap_or_default()
            .replace(',', "");
        self.modal = Some(Modal::Input {
            kind: InputKind::Budget {
                category_id: row.category_id,
                category: row.name,
            },
            text,
            error: None,
        });
    }

    fn delete_rule(&mut self) {
        let Some(rule) = self.data.rules.get(self.rule_sel).cloned() else {
            return;
        };
        let r = telemetry::action("delete_rule", None, |_| -> Result<rules::ApplyStats> {
            self.db.delete_rule(rule.id)?;
            rules::apply(&self.db)
        });
        if let Some(s) = self.report("delete rule", r) {
            self.message = Some(format!(
                "deleted rule {:?}: {} re-categorised, {} cleared",
                rule.pattern, s.changed, s.cleared
            ));
            let _ = self.reload();
        }
    }

    fn move_rule(&mut self, up: bool) {
        let Some(rule) = self.data.rules.get(self.rule_sel).cloned() else {
            return;
        };
        let r = telemetry::action("move_rule", None, |_| -> Result<rules::ApplyStats> {
            self.db.move_rule(rule.id, up)?;
            rules::apply(&self.db)
        });
        if let Some(s) = self.report("move rule", r) {
            let _ = self.reload();
            if let Some(i) = self.data.rules.iter().position(|r| r.id == rule.id) {
                self.rule_sel = i;
            }
            self.message = Some(format!("moved rule: {} re-categorised", s.changed));
        }
    }

    fn on_modal_key(&mut self, key: KeyEvent) {
        let Some(modal) = self.modal.take() else {
            return;
        };
        match modal {
            Modal::Help => {
                if !matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter
                ) {
                    self.modal = Some(Modal::Help);
                }
            }
            Modal::PickCategory {
                txn_id,
                description,
                suggestion,
                mut filter,
                mut sel,
            } => {
                let n = self.picker_options(&filter).len();
                match key.code {
                    KeyCode::Esc => return,
                    KeyCode::Enter => {
                        if let Some(choice) = self.picker_options(&filter).get(sel).cloned() {
                            self.pick_category(txn_id, suggestion, choice);
                        }
                        return;
                    }
                    KeyCode::Up => sel = sel.saturating_sub(1),
                    KeyCode::Down => sel = (sel + 1).min(n.saturating_sub(1)),
                    KeyCode::Backspace => {
                        filter.pop();
                        sel = 0;
                    }
                    KeyCode::Char(c) => {
                        filter.push(c);
                        sel = 0;
                    }
                    _ => {}
                }
                self.modal = Some(Modal::PickCategory {
                    txn_id,
                    description,
                    suggestion,
                    filter,
                    sel,
                });
            }
            Modal::Input {
                kind,
                mut text,
                error,
            } => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => match self.submit_input(&kind, &text) {
                    Ok(msg) => {
                        self.message = Some(msg);
                        let _ = self.reload();
                    }
                    Err(e) => {
                        self.modal = Some(Modal::Input {
                            kind,
                            text,
                            error: Some(format!("{e:#}")),
                        })
                    }
                },
                KeyCode::Backspace => {
                    text.pop();
                    self.modal = Some(Modal::Input { kind, text, error });
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    self.modal = Some(Modal::Input {
                        kind,
                        text,
                        error: None,
                    });
                }
                _ => self.modal = Some(Modal::Input { kind, text, error }),
            },
        }
    }

    fn submit_input(&mut self, kind: &InputKind, text: &str) -> Result<String> {
        match kind {
            InputKind::RulePattern {
                category_id,
                category,
            } => telemetry::action("add_rule", None, |_| {
                let pattern = text.trim();
                if pattern.is_empty() {
                    return Err(eyre!("pattern is empty"));
                }
                regex::RegexBuilder::new(pattern)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| eyre!("{e}"))?;
                self.db.add_rule(pattern, *category_id, sync::now())?;
                let s = rules::apply(&self.db)?;
                info!(pattern, category = %category, assigned = s.assigned, changed = s.changed, "added rule");
                Ok(format!(
                    "rule {pattern:?} → {category}: {} more categorised",
                    s.assigned
                ))
            }),
            InputKind::Budget {
                category_id,
                category,
            } => telemetry::action("set_budget", None, |_| {
                let t = text.trim();
                let cents = if t.is_empty() {
                    None
                } else {
                    Some(crate::money::parse_cents(t)?)
                };
                if cents.is_some_and(|c| c < 0) {
                    return Err(eyre!("budget can't be negative"));
                }
                self.db.set_budget(*category_id, cents)?;
                info!(category = %category, monthly_cents = ?cents, "set budget");
                Ok(match cents {
                    Some(c) => format!("{category}: {}/month", crate::money::format_cents(c)),
                    None => format!("{category}: budget removed"),
                })
            }),
        }
    }
}

pub fn run(paths: Paths, tel: telemetry::Telemetry, flow_only: bool) -> Result<()> {
    let mut app = App::new(paths, &tel)?;
    if flow_only {
        app.tab = Tab::Flow;
    }
    // Live theme reload; palette logs why if it cannot watch, and the theme stays as loaded.
    let _theme_watch = palette::watch().ok();
    let mut terminal = ratatui::init();
    let result = (|| -> Result<()> {
        while !app.quit {
            terminal.draw(|f| crate::ui::draw(f, &mut app))?;
            if event::poll(Duration::from_millis(250))?
                && let Event::Key(key) = event::read()?
            {
                app.on_key(key);
            }
            app.poll_sync();
        }
        Ok(())
    })();
    ratatui::restore();
    info!("TUI exited");
    result
}
