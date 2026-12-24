//! Rendering. Each tab shows at most three views, each differing from its neighbour in one
//! dimension, all following the same cursor:
//!
//! - Inbox: uncategorised list › selected transaction (zoom), with its same-description siblings.
//! - Spending: categories for the month › their transactions › the selected one (zoom).
//! - Cash flow: monthly table | the same months as bars (form).
//! - Budgets: categories vs limit this month | the selected category over 12 months (time).
//! - Net worth: accounts › total history above the selected account's history (time, shared axis).
//! - Rules: ordered rules › transactions the selected rule matches (zoom).
//! - Flow: ledgerline's own telemetry (flowmap).

use chrono::{Local, NaiveDate};
use palette::tui as p;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style, Stylize as _},
    symbols,
    text::{Line, Span},
    widgets::{
        Axis, Bar, BarChart, BarGroup, Block, BorderType, Borders, Chart, Clear, Dataset,
        GraphType, List, ListItem, ListState, Paragraph, Row, Table, TableState, Tabs, Wrap,
    },
};

use crate::{
    app::{App, InputKind, Modal, Tab},
    db::Txn,
    money::format_cents,
    report,
};

fn block(title: impl Into<String>, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { p::accent() } else { p::muted() }))
        .title(Span::styled(
            format!(" {} ", title.into()),
            Style::default().fg(if focused { p::fg_bright() } else { p::subtle() }),
        ))
}

fn highlight() -> Style {
    Style::default()
        .bg(p::selection())
        .fg(p::fg_bright())
        .add_modifier(Modifier::BOLD)
}

/// Rows of `area` a bordered table can show, given `header` header rows.
fn table_rows(area: Rect, header: u16) -> usize {
    area.height.saturating_sub(2 + header) as usize
}

/// A table state whose offset keeps `flowmap::scroll::SCROLL_PADDING` rows around the cursor.
/// `key` names the pane, so each list remembers where it was scrolled to.
fn scrolled(
    offsets: &std::cell::RefCell<std::collections::HashMap<&'static str, usize>>,
    key: &'static str,
    sel: Option<usize>,
    len: usize,
    area: Rect,
    header: u16,
) -> TableState {
    let first = scroll_first(offsets, key, sel, len, table_rows(area, header));
    TableState::default().with_offset(first).with_selected(sel)
}

fn scroll_first(
    offsets: &std::cell::RefCell<std::collections::HashMap<&'static str, usize>>,
    key: &'static str,
    sel: Option<usize>,
    len: usize,
    height: usize,
) -> usize {
    let mut map = offsets.borrow_mut();
    let prev = map.get(key).copied().unwrap_or(0);
    let first = match sel {
        Some(s) => flowmap::scroll::offset(prev, s, len, height),
        // Unfocused pane: stay put, but never past the end.
        None => prev.min(len.saturating_sub(height)),
    };
    map.insert(key, first);
    first
}

fn amount_span(cents: i64) -> Span<'static> {
    Span::styled(
        format_cents(cents),
        Style::default().fg(if cents < 0 { p::error() } else { p::ok() }),
    )
}

fn date(ts: i64) -> String {
    report::local_date(ts).format("%Y-%m-%d").to_string()
}

fn ago(ts: i64) -> String {
    let secs = Local::now().timestamp() - ts;
    match secs {
        // Banks sometimes stamp balances slightly ahead of local time.
        s if s < 0 => "now".to_string(),
        s if s < 90 => format!("{s}s ago"),
        s if s < 5400 => format!("{}m ago", s / 60),
        s if s < 172_800 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

/// Short dollar label for bars: 1234567 cents → "12.3k".
fn short(cents: i64) -> String {
    let d = cents as f64 / 100.0;
    if d.abs() >= 1000.0 {
        format!("{:.1}k", d / 1000.0)
    } else {
        format!("{d:.0}")
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    f.render_widget(
        Block::default().style(Style::default().bg(p::bg()).fg(p::fg())),
        f.area(),
    );
    let [top, body, bottom] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());
    draw_tabs(f, app, top);
    match app.tab {
        Tab::Inbox => draw_inbox(f, app, body),
        Tab::Spending => draw_spending(f, app, body),
        Tab::CashFlow => draw_cash_flow(f, app, body),
        Tab::Budgets => draw_budgets(f, app, body),
        Tab::NetWorth => draw_net_worth(f, app, body),
        Tab::Rules => draw_rules(f, app, body),
        Tab::Flow => app.flow.render(f, body),
    }
    draw_status(f, app, bottom);
    match &app.modal {
        Some(Modal::Help) => draw_help(f),
        Some(Modal::PickCategory {
            description,
            filter,
            sel,
            ..
        }) => {
            let opts = app.picker_options(filter);
            draw_picker(f, &app.offsets, description, filter, *sel, &opts)
        }
        Some(Modal::Input { kind, text, error }) => draw_input(f, kind, text, error.as_deref()),
        None => {}
    }
}

fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    let titles: Vec<Line> = Tab::ALL
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let mut s = format!("{} {}", i + 1, t.title());
            if *t == Tab::Inbox {
                s.push_str(&format!(" ({})", app.inbox().len()));
            }
            Line::from(s)
        })
        .collect();
    let sel = Tab::ALL.iter().position(|t| *t == app.tab).unwrap_or(0);
    let [tabs, month] =
        Layout::horizontal([Constraint::Min(10), Constraint::Length(20)]).areas(area);
    f.render_widget(
        Tabs::new(titles)
            .select(sel)
            .style(Style::default().fg(p::subtle()))
            .highlight_style(
                Style::default()
                    .fg(p::highlight())
                    .add_modifier(Modifier::BOLD),
            )
            .divider(Span::styled("│", Style::default().fg(p::muted()))),
        tabs,
    );
    if matches!(app.tab, Tab::Spending | Tab::Budgets) {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("[ ", Style::default().fg(p::muted())),
                Span::styled(
                    app.month.label(),
                    Style::default().fg(p::fg_bright()).bold(),
                ),
                Span::styled(" ]", Style::default().fg(p::muted())),
            ]))
            .right_aligned(),
            month,
        );
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![];
    match &app.data.last_sync {
        Some(s) => {
            let (mark, color) = if s.ok {
                ("●", p::ok())
            } else {
                ("●", p::error())
            };
            spans.push(Span::styled(format!("{mark} "), Style::default().fg(color)));
            spans.push(Span::raw(format!("{} {} ", s.kind, ago(s.finished))));
            if s.ok {
                spans.push(Span::styled(
                    format!(
                        "+{} ~{} in {} accounts ",
                        s.new_txns, s.updated_txns, s.accounts
                    ),
                    Style::default().fg(p::subtle()),
                ));
            } else {
                spans.push(Span::styled(
                    format!("failed: {} ", s.message),
                    Style::default().fg(p::error()),
                ));
            }
            spans.push(Span::styled(
                format!("trace {} ", &s.trace_id[..s.trace_id.len().min(8)]),
                Style::default().fg(p::muted()),
            ));
        }
        None => spans.push(Span::styled(
            "never synced (s to sync) ",
            Style::default().fg(p::warn()),
        )),
    }
    if app.syncing.is_some() {
        spans.push(Span::styled("fetching… ", Style::default().fg(p::info())));
    }
    spans.push(Span::styled(
        format!(
            "│ {} accounts {} txns ",
            app.data.accounts.len(),
            app.data.txns.len()
        ),
        Style::default().fg(p::subtle()),
    ));
    if let Some(m) = &app.message {
        spans.push(Span::styled(
            format!("│ {m} "),
            Style::default().fg(p::fg_bright()),
        ));
    } else if let Some(s) = app.status.get() {
        let color = if s.level == tracing::Level::ERROR {
            p::error()
        } else {
            p::warn()
        };
        spans.push(Span::styled(
            format!("│ {} {} {}", s.at.format("%H:%M"), s.level, s.text),
            Style::default().fg(color),
        ));
    }
    let [left, right] =
        Layout::horizontal([Constraint::Min(10), Constraint::Length(8)]).areas(area);
    f.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(p::surface())),
        left,
    );
    f.render_widget(
        Paragraph::new("? help")
            .style(Style::default().bg(p::surface()).fg(p::muted()))
            .right_aligned(),
        right,
    );
}

fn txn_table<'a>(txns: &[&'a Txn], show_category: bool) -> (Vec<Row<'a>>, Vec<Constraint>) {
    let rows = txns
        .iter()
        .map(|t| {
            let mut cells = vec![
                Line::from(date(t.posted)).fg(p::subtle()),
                Line::from(amount_span(t.amount_cents)).right_aligned(),
                if t.is_transfer() {
                    Line::from(vec![
                        Span::styled("⇄ ", Style::default().fg(p::info())),
                        Span::raw(t.description.clone()),
                    ])
                } else {
                    Line::from(t.description.clone())
                },
            ];
            if show_category {
                cells.push(Line::from(t.category.clone().unwrap_or_default()).fg(p::subtle()));
            }
            Row::new(cells)
        })
        .collect();
    let mut widths = vec![
        Constraint::Length(10),
        Constraint::Length(11),
        Constraint::Min(10),
    ];
    if show_category {
        widths.push(Constraint::Length(22));
    }
    (rows, widths)
}

/// Facts about one transaction: its own fields, then its siblings with the same description.
fn txn_detail(app: &App, t: &Txn) -> Vec<Line<'static>> {
    let label = |s: &str| Span::styled(format!("{s:<11}"), Style::default().fg(p::muted()));
    let mut lines = vec![
        Line::from(vec![label("date"), Span::raw(date(t.posted))]),
        Line::from(vec![label("account"), Span::raw(t.account.clone())]),
        Line::from(vec![label("amount"), amount_span(t.amount_cents)]),
        Line::from(vec![
            label("category"),
            Span::raw(t.category.clone().unwrap_or_else(|| "—".into())),
        ]),
        Line::from(vec![
            label("set by"),
            Span::raw(t.category_source.clone().unwrap_or_else(|| "—".into())),
        ]),
        Line::from(vec![
            label("transfer"),
            Span::raw(match (t.transfer, t.transfer_by_category()) {
                (true, true) => format!(
                    "yes ({}, category)",
                    t.transfer_source.clone().unwrap_or_default()
                ),
                (true, false) => format!("yes ({})", t.transfer_source.clone().unwrap_or_default()),
                (false, true) => "yes (category)".into(),
                (false, false) => "no".into(),
            }),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            t.description.clone(),
            Style::default().fg(p::fg_bright()),
        )),
    ];
    if let Some(payee) = &t.payee {
        lines.push(Line::from(vec![label("payee"), Span::raw(payee.clone())]));
    }
    if let Some(memo) = &t.memo {
        lines.push(Line::from(vec![label("memo"), Span::raw(memo.clone())]));
    }
    lines.push(Line::from(""));
    let same: Vec<&Txn> = app
        .data
        .txns
        .iter()
        .filter(|o| o.description == t.description)
        .collect();
    let total: i64 = same.iter().map(|o| o.amount_cents).sum();
    lines.push(Line::from(vec![
        label("same text"),
        Span::raw(format!("{} transactions, total ", same.len())),
        amount_span(total),
    ]));
    let mut cats: Vec<(String, usize)> = vec![];
    for o in &same {
        if let Some(c) = &o.category {
            match cats.iter_mut().find(|(n, _)| n == c) {
                Some(e) => e.1 += 1,
                None => cats.push((c.clone(), 1)),
            }
        }
    }
    cats.sort_by(|a, b| b.1.cmp(&a.1));
    for (c, n) in cats.iter().take(4) {
        lines.push(Line::from(vec![
            label(""),
            Span::styled(format!("{n}× {c}"), Style::default().fg(p::subtle())),
        ]));
    }
    lines
}

fn draw_inbox(f: &mut Frame, app: &mut App, area: Rect) {
    let [list, detail] =
        Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)]).areas(area);
    let inbox = app.inbox();
    let total: i64 = inbox.iter().map(|t| t.amount_cents).sum();
    let transfers = inbox.iter().filter(|t| t.is_transfer()).count();
    let (rows, widths) = txn_table(&inbox, false);
    let mut st = scrolled(
        &app.offsets,
        "inbox",
        Some(app.inbox_sel),
        inbox.len(),
        list,
        0,
    );
    f.render_stateful_widget(
        Table::new(rows, widths)
            .block(block(
                format!(
                    "Uncategorised · {} · ⇄ {} · net {}",
                    inbox.len(),
                    transfers,
                    format_cents(total)
                ),
                true,
            ))
            .row_highlight_style(highlight()),
        list,
        &mut st,
    );
    let lines = match inbox.get(app.inbox_sel) {
        Some(t) => txn_detail(app, t),
        None => vec![Line::from("Nothing to categorise.").fg(p::muted())],
    };
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block("Transaction · c categorise · t transfer", false)),
        detail,
    );
}

fn draw_spending(f: &mut Frame, app: &mut App, area: Rect) {
    let [cats_a, txns_a, detail_a] = Layout::horizontal([
        Constraint::Percentage(30),
        Constraint::Percentage(45),
        Constraint::Percentage(25),
    ])
    .areas(area);
    let cats = app.spend_categories();
    let total: i64 = cats
        .iter()
        .filter(|c| !c.transfer)
        .map(|c| c.spent_cents)
        .sum();
    let transfer_net: i64 = cats
        .iter()
        .filter(|c| c.transfer)
        .map(|c| c.spent_cents)
        .sum();
    let rows: Vec<Row> = cats
        .iter()
        .map(|c| {
            if c.transfer {
                // Transfers section: net out of the synced accounts, no share of spending.
                return Row::new(vec![
                    Line::from(vec![
                        Span::styled("⇄ ", Style::default().fg(p::info())),
                        Span::raw(c.name.clone()),
                    ]),
                    Line::from(format_cents(c.spent_cents))
                        .right_aligned()
                        .fg(p::info()),
                    Line::from(""),
                    Line::from(c.count.to_string())
                        .right_aligned()
                        .fg(p::muted()),
                ]);
            }
            let pct = if total > 0 {
                c.spent_cents * 100 / total
            } else {
                0
            };
            Row::new(vec![
                Line::from(c.name.clone()),
                Line::from(format_cents(c.spent_cents)).right_aligned(),
                Line::from(format!("{pct}%"))
                    .right_aligned()
                    .fg(p::subtle()),
                Line::from(c.count.to_string())
                    .right_aligned()
                    .fg(p::muted()),
            ])
        })
        .collect();
    let mut st = scrolled(
        &app.offsets,
        "spend_cats",
        Some(app.spend_cat_sel),
        cats.len(),
        cats_a,
        0,
    );
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Min(10),
                Constraint::Length(11),
                Constraint::Length(4),
                Constraint::Length(4),
            ],
        )
        .block(block(
            format!(
                "{} · spent {} · ⇄ net out {}",
                app.month.label(),
                format_cents(total),
                format_cents(transfer_net)
            ),
            app.spend_focus == 0,
        ))
        .row_highlight_style(highlight()),
        cats_a,
        &mut st,
    );
    let txns = app.spend_txns();
    let (rows, widths) = txn_table(&txns, false);
    let title = cats
        .get(app.spend_cat_sel)
        .map(|c| c.name.clone())
        .unwrap_or_default();
    let mut st = scrolled(
        &app.offsets,
        "spend_txns",
        (app.spend_focus >= 1).then_some(app.spend_txn_sel),
        txns.len(),
        txns_a,
        0,
    );
    f.render_stateful_widget(
        Table::new(rows, widths)
            .block(block(
                format!("{title} · {}", txns.len()),
                app.spend_focus == 1,
            ))
            .row_highlight_style(highlight()),
        txns_a,
        &mut st,
    );
    let lines = match txns.get(app.spend_txn_sel) {
        Some(t) => txn_detail(app, t),
        None => vec![],
    };
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block("Transaction", app.spend_focus == 2)),
        detail_a,
    );
}

fn draw_cash_flow(f: &mut Frame, app: &mut App, area: Rect) {
    let [table_a, chart_a] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area);
    let flow = app.cash_flow();
    let rows: Vec<Row> = flow
        .iter()
        .map(|(m, fl)| {
            Row::new(vec![
                Line::from(m.label()),
                Line::from(amount_span(fl.income_cents)).right_aligned(),
                Line::from(amount_span(-fl.spending_cents)).right_aligned(),
                Line::from(amount_span(fl.net())).right_aligned(),
                Line::from(fl.transfers.to_string())
                    .right_aligned()
                    .fg(p::muted()),
            ])
        })
        .collect();
    let (inc, sp): (i64, i64) = flow.iter().fold((0, 0), |a, (_, fl)| {
        (a.0 + fl.income_cents, a.1 + fl.spending_cents)
    });
    let mut st = scrolled(
        &app.offsets,
        "cash_flow",
        Some(app.flow_sel),
        flow.len(),
        table_a,
        1,
    );
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(8),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(12),
                Constraint::Length(9),
            ],
        )
        .header(
            Row::new(["month", "income", "spending", "net", "transfers"])
                .style(Style::default().fg(p::muted())),
        )
        .block(block(
            format!(
                "12 months · income {} · spending {} · net {}",
                format_cents(inc),
                format_cents(sp),
                format_cents(inc - sp)
            ),
            true,
        ))
        .row_highlight_style(highlight()),
        table_a,
        &mut st,
    );
    let inner_w = chart_a.width.saturating_sub(2) as usize;
    let per_group = (inner_w / flow.len().max(1)).max(3);
    let bar_w = ((per_group - 1) / 2).max(1) as u16;
    let groups: Vec<BarGroup> = flow
        .iter()
        .enumerate()
        .map(|(i, (m, fl))| {
            let sel = i == app.flow_sel;
            let label_style = if sel {
                Style::default().fg(p::highlight()).bold()
            } else {
                Style::default().fg(p::muted())
            };
            BarGroup::default()
                .label(Line::styled(format!("{:02}", m.month), label_style))
                .bars(&[
                    Bar::default()
                        .value(fl.income_cents.max(0) as u64)
                        .text_value(short(fl.income_cents))
                        .style(Style::default().fg(p::ok())),
                    Bar::default()
                        .value(fl.spending_cents.max(0) as u64)
                        .text_value(short(fl.spending_cents))
                        .style(Style::default().fg(p::error())),
                ])
        })
        .collect();
    let mut chart = BarChart::default()
        .bar_width(bar_w)
        .bar_gap(0)
        .group_gap(1)
        .block(block("Income (green) · spending (red)", false));
    for g in groups {
        chart = chart.data(g);
    }
    f.render_widget(chart, chart_a);
}

fn draw_budgets(f: &mut Frame, app: &mut App, area: Rect) {
    let [table_a, chart_a] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(area);
    let rows_data = app.budget_rows();
    let rows: Vec<Row> = rows_data
        .iter()
        .map(|r| {
            let (limit, left, pct) = match r.limit_cents {
                Some(l) => (
                    format_cents(l),
                    Line::from(amount_span(l - r.spent_cents)).right_aligned(),
                    if l > 0 {
                        format!("{}%", r.spent_cents * 100 / l)
                    } else {
                        "—".into()
                    },
                ),
                None => (
                    "—".into(),
                    Line::from("—").right_aligned().fg(p::muted()),
                    "".into(),
                ),
            };
            let over = r.limit_cents.is_some_and(|l| r.spent_cents > l);
            Row::new(vec![
                Line::from(r.name.clone()),
                Line::from(limit).right_aligned().fg(p::subtle()),
                Line::from(format_cents(r.spent_cents)).right_aligned(),
                left,
                Line::from(pct)
                    .right_aligned()
                    .fg(if over { p::error() } else { p::subtle() }),
            ])
        })
        .collect();
    let (lim, spent): (i64, i64) = rows_data
        .iter()
        .filter(|r| r.limit_cents.is_some())
        .fold((0, 0), |a, r| {
            (a.0 + r.limit_cents.unwrap_or(0), a.1 + r.spent_cents)
        });
    let mut st = scrolled(
        &app.offsets,
        "budgets",
        Some(app.budget_sel),
        rows_data.len(),
        table_a,
        1,
    );
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Min(12),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Length(5),
            ],
        )
        .header(
            Row::new(["category", "limit", "spent", "left", "used"])
                .style(Style::default().fg(p::muted())),
        )
        .block(block(
            format!(
                "{} · budgeted {} · spent {} · b set",
                app.month.label(),
                format_cents(lim),
                format_cents(spent)
            ),
            true,
        ))
        .row_highlight_style(highlight()),
        table_a,
        &mut st,
    );
    let Some(sel) = rows_data.get(app.budget_sel) else {
        f.render_widget(block("History", false), chart_a);
        return;
    };
    let months = app.month.trailing(12);
    let hist = report::category_by_month(&app.data.txns, sel.category_id, &months);
    let inner_w = chart_a.width.saturating_sub(2) as usize;
    let bar_w = ((inner_w / 12).saturating_sub(1)).max(1) as u16;
    let bars: Vec<Bar> = hist
        .iter()
        .map(|(m, c)| {
            let over = sel.limit_cents.is_some_and(|l| *c > l);
            Bar::default()
                .value((*c).max(0) as u64)
                .text_value(short(*c))
                .label(Line::from(format!("{:02}", m.month)))
                .style(Style::default().fg(if over { p::error() } else { p::info() }))
        })
        .collect();
    let limit = sel
        .limit_cents
        .map(|l| format!("limit {}", format_cents(l)))
        .unwrap_or_else(|| "no limit".into());
    f.render_widget(
        BarChart::default()
            .data(BarGroup::default().bars(&bars))
            .bar_width(bar_w)
            .bar_gap(1)
            .block(block(format!("{} · 12 months · {limit}", sel.name), false)),
        chart_a,
    );
}

fn draw_net_worth(f: &mut Frame, app: &mut App, area: Rect) {
    let [list_a, charts_a] =
        Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)]).areas(area);
    let accts = &app.data.accounts;
    let total: i64 = accts.iter().map(|a| a.balance_cents).sum();
    let rows: Vec<Row> = accts
        .iter()
        .map(|a| {
            Row::new(vec![
                Line::from(a.org.clone()).fg(p::subtle()),
                Line::from(a.name.clone()),
                Line::from(amount_span(a.balance_cents)).right_aligned(),
                // Totals add every currency as-is; flag the ones that aren't USD.
                Line::from(if a.currency == "USD" {
                    String::new()
                } else {
                    a.currency.clone()
                })
                .fg(p::warn()),
                Line::from(ago(a.balance_at)).right_aligned().fg(p::muted()),
            ])
        })
        .collect();
    let mut st = scrolled(
        &app.offsets,
        "accounts",
        Some(app.nw_sel),
        accts.len(),
        list_a,
        1,
    );
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(12),
                Constraint::Min(10),
                Constraint::Length(13),
                Constraint::Length(4),
                Constraint::Length(8),
            ],
        )
        .header(
            Row::new(["bank", "account", "balance", "", "as of"])
                .style(Style::default().fg(p::muted())),
        )
        .block(block(
            format!("Accounts · net worth {}", format_cents(total)),
            true,
        ))
        .row_highlight_style(highlight()),
        list_a,
        &mut st,
    );
    let today = Local::now().date_naive();
    let total_hist = report::net_worth_history(accts, &app.data.txns, today);
    let [top, bottom] =
        Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(charts_a);
    // Both charts share the total's date range so they line up.
    let Some(first) = total_hist.first().map(|(d, _)| *d) else {
        f.render_widget(
            Paragraph::new("No balances yet – press s to sync.")
                .fg(p::muted())
                .block(block("Net worth", false)),
            charts_a,
        );
        return;
    };
    history_chart(f, top, "Net worth", &total_hist, first, today, p::accent());
    if let Some(a) = accts.get(app.nw_sel) {
        let hist = report::balance_history(a, &app.data.txns, today);
        history_chart(
            f,
            bottom,
            &format!("{} · {}", a.org, a.name),
            &hist,
            first,
            today,
            p::info(),
        );
    }
}

fn history_chart(
    f: &mut Frame,
    area: Rect,
    title: &str,
    hist: &[(NaiveDate, i64)],
    first: NaiveDate,
    last: NaiveDate,
    color: ratatui::style::Color,
) {
    let points: Vec<(f64, f64)> = hist
        .iter()
        .map(|(d, c)| ((*d - first).num_days() as f64, *c as f64 / 100.0))
        .collect();
    let span_days = ((last - first).num_days().max(1)) as f64;
    let (lo, hi) = points
        .iter()
        .fold((f64::MAX, f64::MIN), |(lo, hi), (_, y)| {
            (lo.min(*y), hi.max(*y))
        });
    let (lo, hi) = if lo > hi {
        (0.0, 1.0)
    } else if (hi - lo).abs() < 1.0 {
        (lo - 1.0, hi + 1.0)
    } else {
        (lo, hi)
    };
    let mid = first + chrono::Duration::days((span_days / 2.0) as i64);
    let ds = Dataset::default()
        .marker(symbols::Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::default().fg(color))
        .data(&points);
    let now = hist
        .last()
        .map(|(_, c)| format_cents(*c))
        .unwrap_or_default();
    f.render_widget(
        Chart::new(vec![ds])
            .block(block(format!("{title} · {now}"), false))
            .x_axis(
                Axis::default()
                    .bounds([0.0, span_days])
                    .labels([
                        first.format("%Y-%m-%d").to_string(),
                        mid.format("%m-%d").to_string(),
                        last.format("%Y-%m-%d").to_string(),
                    ])
                    .style(Style::default().fg(p::muted())),
            )
            .y_axis(
                Axis::default()
                    .bounds([lo, hi])
                    .labels([format!("{lo:.0}"), format!("{hi:.0}")])
                    .style(Style::default().fg(p::muted())),
            ),
        area,
    );
}

fn draw_rules(f: &mut Frame, app: &mut App, area: Rect) {
    let [list_a, matches_a] =
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(area);
    let counts: Vec<usize> = {
        let compiled = crate::rules::compile(app.data.rules.clone());
        // Count what each rule actually wins (first match), not every match.
        let mut c = vec![0usize; app.data.rules.len()];
        for t in &app.data.txns {
            if t.category_source.as_deref() == Some("manual") {
                continue;
            }
            if let Some(m) = crate::rules::first_match(&compiled, &t.match_text())
                && let Some(i) = app.data.rules.iter().position(|r| r.id == m.rule.id)
            {
                c[i] += 1;
            }
        }
        c
    };
    let rows: Vec<Row> = app
        .data
        .rules
        .iter()
        .zip(&counts)
        .map(|(r, n)| {
            Row::new(vec![
                Line::from(r.position.to_string()).fg(p::muted()),
                Line::from(r.pattern.clone()),
                Line::from(r.category.clone()).fg(p::subtle()),
                Line::from(n.to_string()).right_aligned(),
            ])
        })
        .collect();
    let mut st = scrolled(
        &app.offsets,
        "rules",
        Some(app.rule_sel),
        app.data.rules.len(),
        list_a,
        1,
    );
    f.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Min(10),
                Constraint::Length(22),
                Constraint::Length(5),
            ],
        )
        .header(
            Row::new(["#", "pattern", "category", "wins"]).style(Style::default().fg(p::muted())),
        )
        .block(block(
            format!(
                "Rules · {} · first match wins · +/- move · d delete",
                app.data.rules.len()
            ),
            true,
        ))
        .row_highlight_style(highlight()),
        list_a,
        &mut st,
    );
    let matches = app.rule_matches();
    let (rows, widths) = txn_table(&matches, true);
    f.render_widget(
        Table::new(rows, widths).block(block(format!("Matches · {}", matches.len()), false)),
        matches_a,
    );
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn draw_help(f: &mut Frame) {
    let lines = [
        ("1–7", "switch tab"),
        ("↑↓ j/k e/n", "move"),
        ("←→ h/l/i Tab", "move between panes (Spending)"),
        ("[ ]", "previous / next month (Spending, Budgets)"),
        ("s", "sync now"),
        ("S", "backfill older history (daily request budget)"),
        ("c", "categorise selected transaction (then offers a rule)"),
        ("u", "clear category (rules may claim it again)"),
        ("t", "toggle transfer flag"),
        ("b", "set or clear a budget (Budgets)"),
        ("+ - d", "move up / down, delete rule (Rules)"),
        ("q / Ctrl+C", "quit"),
    ];
    let area = centered(f.area(), 64, lines.len() as u16 + 2);
    f.render_widget(Clear, area);
    let text: Vec<Line> = lines
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("{k:<16}"), Style::default().fg(p::accent())),
                Span::raw(*d),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(text)
            .block(block("Keys", true))
            .style(Style::default().bg(p::surface())),
        area,
    );
}

fn draw_picker(
    f: &mut Frame,
    offsets: &std::cell::RefCell<std::collections::HashMap<&'static str, usize>>,
    description: &str,
    filter: &str,
    sel: usize,
    opts: &[(Option<i64>, String)],
) {
    let area = centered(f.area(), 60, 20);
    f.render_widget(Clear, area);
    let outer = block(
        format!(
            "Category for {}",
            description.chars().take(36).collect::<String>()
        ),
        true,
    )
    .style(Style::default().bg(p::surface()));
    let inner = outer.inner(area);
    f.render_widget(outer, area);
    let [input, list] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .areas(inner);
    f.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("filter ", Style::default().fg(p::muted())),
                Span::raw(filter.to_string()),
                Span::styled("▏", Style::default().fg(p::accent())),
            ]),
            Line::from(Span::styled(
                "type to filter · new names create a category · Enter pick · Esc cancel",
                Style::default().fg(p::muted()),
            )),
        ]),
        input,
    );
    let items: Vec<ListItem> = opts
        .iter()
        .map(|(id, name)| match id {
            Some(_) => ListItem::new(name.clone()),
            None => ListItem::new(Line::from(vec![
                Span::styled("create ", Style::default().fg(p::warn())),
                Span::raw(name.clone()),
            ])),
        })
        .collect();
    let first = scroll_first(
        offsets,
        "picker",
        Some(sel),
        opts.len(),
        list.height as usize,
    );
    let mut st = ListState::default()
        .with_offset(first)
        .with_selected(Some(sel));
    f.render_stateful_widget(List::new(items).highlight_style(highlight()), list, &mut st);
}

fn draw_input(f: &mut Frame, kind: &InputKind, text: &str, error: Option<&str>) {
    let (title, hint) = match kind {
        InputKind::RulePattern { category, .. } => (
            format!("Save a rule → {category}?"),
            "case-insensitive regex over description, payee and memo · Enter save · Esc skip",
        ),
        InputKind::Budget { category, .. } => (
            format!("Monthly budget for {category}"),
            "amount like 250 or 250.00 · empty removes · Enter save · Esc cancel",
        ),
    };
    let area = centered(f.area(), 70, 6);
    f.render_widget(Clear, area);
    let mut lines = vec![
        Line::from(vec![
            Span::raw(text.to_string()),
            Span::styled("▏", Style::default().fg(p::accent())),
        ]),
        Line::from(Span::styled(hint, Style::default().fg(p::muted()))),
    ];
    if let Some(e) = error {
        lines.push(Line::from(Span::styled(
            e.to_string(),
            Style::default().fg(p::error()),
        )));
    }
    f.render_widget(
        Paragraph::new(lines)
            .block(block(title, true))
            .style(Style::default().bg(p::surface())),
        area,
    );
}
