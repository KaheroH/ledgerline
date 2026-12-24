//! Pure computations behind the views: month buckets, category totals, cash flow, budgets and
//! balance history. Everything takes the loaded rows and returns numbers; no SQL, no UI.
//!
//! Classification: transfers count nowhere. A transaction is a transfer when it's flagged as one
//! or sits in a "Transfer…" category. A transaction in an "Income…" category is income; in any
//! other category it's spending, net (a refund lowers that category's total).
//! Uncategorised money out is spending and uncategorised money in is income.

use std::collections::{BTreeMap, HashMap};

use chrono::{Datelike, Local, NaiveDate, TimeZone};

use crate::db::{Account, Txn, is_income, is_transfer_category};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Month {
    pub year: i32,
    pub month: u32,
}

impl Month {
    pub fn of(ts: i64) -> Self {
        let d = local_date(ts);
        Self {
            year: d.year(),
            month: d.month(),
        }
    }
    pub fn now() -> Self {
        Self::of(Local::now().timestamp())
    }
    pub fn prev(self) -> Self {
        if self.month == 1 {
            Self {
                year: self.year - 1,
                month: 12,
            }
        } else {
            Self {
                year: self.year,
                month: self.month - 1,
            }
        }
    }
    pub fn next(self) -> Self {
        if self.month == 12 {
            Self {
                year: self.year + 1,
                month: 1,
            }
        } else {
            Self {
                year: self.year,
                month: self.month + 1,
            }
        }
    }
    pub fn label(self) -> String {
        format!("{}-{:02}", self.year, self.month)
    }
    /// The `n` months ending at (and including) self, oldest first.
    pub fn trailing(self, n: usize) -> Vec<Month> {
        let mut v = Vec::with_capacity(n);
        let mut m = self;
        for _ in 0..n {
            v.push(m);
            m = m.prev();
        }
        v.reverse();
        v
    }
}

pub fn local_date(ts: i64) -> NaiveDate {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|d| d.date_naive())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Transfer,
    Income,
    Spending,
}

pub fn classify(t: &Txn) -> Class {
    if t.is_transfer() {
        return Class::Transfer;
    }
    match &t.category {
        Some(c) if is_income(c) => Class::Income,
        Some(_) => Class::Spending,
        None if t.amount_cents > 0 => Class::Income,
        None => Class::Spending,
    }
}

pub const UNCATEGORISED: &str = "(uncategorised)";

#[derive(Debug, Clone)]
pub struct CategoryTotal {
    pub category_id: Option<i64>,
    pub name: String,
    /// Positive means money spent.
    pub spent_cents: i64,
    pub count: usize,
    /// A row of the transfers section: excluded from spending totals.
    pub transfer: bool,
}

/// Spending per category for one month, biggest first.
pub fn spending_by_category(txns: &[Txn], month: Month) -> Vec<CategoryTotal> {
    let mut map: HashMap<Option<i64>, CategoryTotal> = HashMap::new();
    for t in txns
        .iter()
        .filter(|t| Month::of(t.posted) == month && classify(t) == Class::Spending)
    {
        let e = map.entry(t.category_id).or_insert_with(|| CategoryTotal {
            category_id: t.category_id,
            name: t
                .category
                .clone()
                .unwrap_or_else(|| UNCATEGORISED.to_string()),
            spent_cents: 0,
            count: 0,
            transfer: false,
        });
        e.spent_cents -= t.amount_cents;
        e.count += 1;
    }
    let mut v: Vec<_> = map.into_values().collect();
    v.sort_by(|a, b| b.spent_cents.cmp(&a.spent_cents).then(a.name.cmp(&b.name)));
    v
}

/// Categorised transfers of one month per category, by name. `spent_cents` is the net amount
/// that left the synced accounts: 0 when both sides of a transfer are synced and categorised.
/// Uncategorised transfers are left to the inbox.
pub fn transfers_by_category(txns: &[Txn], month: Month) -> Vec<CategoryTotal> {
    let mut map: BTreeMap<String, CategoryTotal> = BTreeMap::new();
    for t in txns.iter().filter(|t| {
        Month::of(t.posted) == month && classify(t) == Class::Transfer && t.category_id.is_some()
    }) {
        let name = t.category.clone().unwrap_or_default();
        let e = map.entry(name.clone()).or_insert_with(|| CategoryTotal {
            category_id: t.category_id,
            name,
            spent_cents: 0,
            count: 0,
            transfer: true,
        });
        e.spent_cents -= t.amount_cents;
        e.count += 1;
    }
    map.into_values().collect()
}

/// Transactions of one month in one category (None = uncategorised) and class, newest first.
pub fn txns_in(txns: &[Txn], month: Month, category_id: Option<i64>, class: Class) -> Vec<&Txn> {
    txns.iter()
        .filter(|t| {
            Month::of(t.posted) == month && classify(t) == class && t.category_id == category_id
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MonthFlow {
    pub income_cents: i64,
    pub spending_cents: i64,
    pub transfers: usize,
}

impl MonthFlow {
    pub fn net(&self) -> i64 {
        self.income_cents - self.spending_cents
    }
}

/// Income and spending for each of `months`.
pub fn cash_flow(txns: &[Txn], months: &[Month]) -> Vec<(Month, MonthFlow)> {
    let mut map: BTreeMap<Month, MonthFlow> =
        months.iter().map(|m| (*m, MonthFlow::default())).collect();
    for t in txns {
        if let Some(f) = map.get_mut(&Month::of(t.posted)) {
            match classify(t) {
                Class::Income => f.income_cents += t.amount_cents,
                Class::Spending => f.spending_cents -= t.amount_cents,
                Class::Transfer => f.transfers += 1,
            }
        }
    }
    map.into_iter().collect()
}

/// Net spending in one category per month.
pub fn category_by_month(txns: &[Txn], category_id: i64, months: &[Month]) -> Vec<(Month, i64)> {
    let mut map: BTreeMap<Month, i64> = months.iter().map(|m| (*m, 0)).collect();
    for t in txns
        .iter()
        .filter(|t| t.category_id == Some(category_id) && !t.is_transfer())
    {
        if let Some(v) = map.get_mut(&Month::of(t.posted)) {
            *v -= t.amount_cents;
        }
    }
    map.into_iter().collect()
}

#[derive(Debug, Clone)]
pub struct BudgetRow {
    pub category_id: i64,
    pub name: String,
    pub limit_cents: Option<i64>,
    pub spent_cents: i64,
}

/// Every spending category with a budget or with spending this month; budgeted ones first.
pub fn budget_rows(
    txns: &[Txn],
    categories: &[crate::db::Category],
    budgets: &[(i64, i64)],
    month: Month,
) -> Vec<BudgetRow> {
    let limits: HashMap<i64, i64> = budgets.iter().copied().collect();
    let spent: HashMap<Option<i64>, i64> = spending_by_category(txns, month)
        .into_iter()
        .map(|c| (c.category_id, c.spent_cents))
        .collect();
    let mut rows: Vec<BudgetRow> = categories
        .iter()
        .filter(|c| !is_income(&c.name) && !is_transfer_category(&c.name))
        .filter(|c| limits.contains_key(&c.id) || spent.contains_key(&Some(c.id)))
        .map(|c| BudgetRow {
            category_id: c.id,
            name: c.name.clone(),
            limit_cents: limits.get(&c.id).copied(),
            spent_cents: spent.get(&Some(c.id)).copied().unwrap_or(0),
        })
        .collect();
    rows.sort_by(|a, b| {
        b.limit_cents
            .is_some()
            .cmp(&a.limit_cents.is_some())
            .then(a.name.cmp(&b.name))
    });
    rows
}

/// Daily end-of-day balances for one account, reconstructed backwards from the current balance
/// through its transactions. Returns (day, balance) from its first transaction day to `today`.
pub fn balance_history(account: &Account, txns: &[Txn], today: NaiveDate) -> Vec<(NaiveDate, i64)> {
    let mut by_day: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    for t in txns.iter().filter(|t| t.account_id == account.id) {
        *by_day.entry(local_date(t.posted)).or_default() += t.amount_cents;
    }
    let balance_day = local_date(account.balance_at).min(today);
    let first = by_day
        .keys()
        .next()
        .copied()
        .unwrap_or(balance_day)
        .min(balance_day);
    // Balance at end of `balance_day` is known; walk back subtracting each day's movement,
    // and forward adding movements after it (normally none).
    let mut out = BTreeMap::new();
    let mut bal = account.balance_cents;
    let mut d = balance_day;
    out.insert(d, bal);
    while d > first {
        bal -= by_day.get(&d).copied().unwrap_or(0);
        d = d.pred_opt().expect("date in range");
        out.insert(d, bal);
    }
    let mut bal = account.balance_cents;
    let mut d = balance_day;
    while d < today {
        d = d.succ_opt().expect("date in range");
        bal += by_day.get(&d).copied().unwrap_or(0);
        out.insert(d, bal);
    }
    out.into_iter().collect()
}

/// Sum of every account's history per day; an account contributes nothing before its first day.
pub fn net_worth_history(
    accounts: &[Account],
    txns: &[Txn],
    today: NaiveDate,
) -> Vec<(NaiveDate, i64)> {
    let mut total: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    for a in accounts {
        for (d, b) in balance_history(a, txns, today) {
            *total.entry(d).or_default() += b;
        }
    }
    total.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn txn(
        id: i64,
        account_id: i64,
        posted: i64,
        amount: i64,
        cat: Option<(i64, &str)>,
        transfer: bool,
    ) -> Txn {
        Txn {
            id,
            account_id,
            account: "A".into(),
            posted,
            amount_cents: amount,
            description: format!("t{id}"),
            payee: None,
            memo: None,
            category_id: cat.map(|c| c.0),
            category: cat.map(|c| c.1.to_string()),
            category_source: None,
            transfer,
            transfer_source: None,
        }
    }

    fn ts(y: i32, m: u32, d: u32) -> i64 {
        Local
            .with_ymd_and_hms(y, m, d, 12, 0, 0)
            .single()
            .unwrap()
            .timestamp()
    }

    #[test]
    fn month_arithmetic() {
        let m = Month {
            year: 2026,
            month: 1,
        };
        assert_eq!(
            m.prev(),
            Month {
                year: 2025,
                month: 12
            }
        );
        assert_eq!(m.prev().next(), m);
        let t = m.trailing(3);
        assert_eq!(
            t.iter().map(|m| m.label()).collect::<Vec<_>>(),
            ["2025-11", "2025-12", "2026-01"]
        );
    }

    #[test]
    fn transfer_categories_are_transfers() {
        let sav = Some((7, "Transfer:Savings"));
        let card = Some((8, "Transfer:Credit card"));
        let dining = Some((9, "Expenses:Dining"));
        let txns = vec![
            // Both sides synced and categorised: nets to 0.
            txn(1, 1, ts(2026, 12, 3), -20_000, sav, false),
            txn(2, 2, ts(2026, 12, 3), 20_000, sav, false),
            // One-sided card payment, made a transfer by its category alone.
            txn(3, 1, ts(2026, 12, 9), -45_000, card, false),
            // Flagged pair side given a non-transfer category: the flag still wins.
            txn(4, 1, ts(2026, 12, 10), -3_000, dining, true),
            // Uncategorised transfer: inbox only, not in the transfers section.
            txn(5, 1, ts(2026, 12, 11), -7_000, None, true),
            txn(6, 1, ts(2026, 12, 12), -1_500, dining, false),
        ];
        let dec = Month {
            year: 2026,
            month: 12,
        };
        assert_eq!(classify(&txns[2]), Class::Transfer);
        assert_eq!(classify(&txns[3]), Class::Transfer);
        let spend = spending_by_category(&txns, dec);
        assert_eq!(spend.len(), 1);
        assert_eq!((spend[0].spent_cents, spend[0].count), (1_500, 1));
        let tr = transfers_by_category(&txns, dec);
        let got: Vec<_> = tr
            .iter()
            .map(|c| (c.name.as_str(), c.spent_cents, c.count, c.transfer))
            .collect();
        assert_eq!(
            got,
            [
                ("Expenses:Dining", 3_000, 1, true),
                ("Transfer:Credit card", 45_000, 1, true),
                ("Transfer:Savings", 0, 2, true),
            ]
        );
        assert_eq!(txns_in(&txns, dec, Some(9), Class::Transfer).len(), 1);
        assert_eq!(txns_in(&txns, dec, Some(9), Class::Spending).len(), 1);
        let flow = cash_flow(&txns, &[dec]);
        assert_eq!((flow[0].1.spending_cents, flow[0].1.transfers), (1_500, 5));
        let cats = vec![
            crate::db::Category {
                id: 7,
                name: "Transfer:Savings".into(),
            },
            crate::db::Category {
                id: 9,
                name: "Expenses:Dining".into(),
            },
        ];
        let rows = budget_rows(&txns, &cats, &[(7, 100)], dec);
        assert_eq!(rows.iter().map(|r| r.category_id).collect::<Vec<_>>(), [9]);
    }

    #[test]
    fn classification_and_totals() {
        let groc = Some((1, "Expenses:Groceries"));
        let pay = Some((2, "Income:Salary"));
        let txns = vec![
            txn(1, 1, ts(2026, 12, 3), -5_000, groc, false),
            txn(2, 1, ts(2026, 12, 4), 1_000, groc, false), // refund nets against groceries
            txn(3, 1, ts(2026, 12, 5), 300_000, pay, false),
            txn(4, 1, ts(2026, 12, 6), -2_500, None, false),
            txn(5, 1, ts(2026, 12, 7), -50_000, None, true), // transfer: ignored
            txn(6, 1, ts(2026, 11, 7), -9_999, groc, false), // other month
        ];
        let dec = Month {
            year: 2026,
            month: 12,
        };
        let totals = spending_by_category(&txns, dec);
        assert_eq!(totals.len(), 2);
        assert_eq!(
            (
                totals[0].name.as_str(),
                totals[0].spent_cents,
                totals[0].count
            ),
            ("Expenses:Groceries", 4_000, 2)
        );
        assert_eq!(
            (totals[1].name.as_str(), totals[1].spent_cents),
            (UNCATEGORISED, 2_500)
        );
        let flow = cash_flow(
            &txns,
            &[
                Month {
                    year: 2026,
                    month: 11,
                },
                dec,
            ],
        );
        assert_eq!(flow[1].1.income_cents, 300_000);
        assert_eq!(flow[1].1.spending_cents, 6_500);
        assert_eq!(flow[1].1.transfers, 1);
        assert_eq!(flow[1].1.net(), 293_500);
        assert_eq!(flow[0].1.spending_cents, 9_999);
    }

    #[test]
    fn balance_reconstruction() {
        let acct = Account {
            id: 1,
            name: "C".into(),
            org: "B".into(),
            currency: "USD".into(),
            balance_cents: 10_000,
            balance_at: ts(2026, 12, 10),
        };
        let txns = vec![
            txn(1, 1, ts(2026, 12, 8), -2_000, None, false),
            txn(2, 1, ts(2026, 12, 10), 500, None, false),
        ];
        let h = balance_history(&acct, &txns, NaiveDate::from_ymd_opt(2026, 12, 11).unwrap());
        let get = |d: u32| {
            h.iter()
                .find(|(day, _)| *day == NaiveDate::from_ymd_opt(2026, 12, d).unwrap())
                .unwrap()
                .1
        };
        assert_eq!(get(11), 10_000);
        assert_eq!(get(10), 10_000);
        assert_eq!(get(9), 9_500); // before the +5.00 on the 10th
        assert_eq!(get(8), 9_500);
        assert_eq!(
            h.first().unwrap().0,
            NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()
        );
    }
}
