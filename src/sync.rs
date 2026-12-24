//! One sync: fetch from the provider, upsert into SQLite, then re-run rules and transfer
//! detection. Every run is recorded in `sync_runs` with its trace ID, success or not.

use color_eyre::eyre::Result;
use tracing::{debug, info, instrument, warn};

use crate::{
    db::{Db, NewTxn, Upsert},
    provider::Provider,
    rules,
};

/// First sync reaches this far back. SimpleFIN Bridge caps a request at 90 days and reports an
/// error when asked for exactly 90, so stay one day inside.
pub const INITIAL_DAYS: i64 = 89;
/// Later syncs re-read this much before the last successful one, to catch late-posting entries.
pub const OVERLAP_DAYS: i64 = 14;
/// Longest range per request. SimpleFIN Bridge warns past 45 days and says it may start capping.
pub const WINDOW_DAYS: i64 = 45;

/// `[start, now)` split into consecutive windows of at most `WINDOW_DAYS`; the last is open-ended.
pub fn windows(start: i64, now: i64) -> Vec<(i64, Option<i64>)> {
    let step = WINDOW_DAYS * 86_400;
    let mut out = vec![];
    let mut s = start;
    while now - s > step {
        out.push((s, Some(s + step)));
        s += step;
    }
    out.push((s, None));
    out
}

#[derive(Debug, Default, Clone)]
pub struct Outcome {
    pub accounts: usize,
    pub new_txns: usize,
    pub updated_txns: usize,
    pub categorised: usize,
    pub transfer_pairs: usize,
    pub provider_errors: Vec<String>,
}

impl Outcome {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "{} accounts, {} new, {} updated, {} categorised by rules, {} transfer pairs",
            self.accounts, self.new_txns, self.updated_txns, self.categorised, self.transfer_pairs
        );
        if !self.provider_errors.is_empty() {
            s.push_str(&format!(
                "; provider errors: {}",
                self.provider_errors.join(" | ")
            ));
        }
        s
    }
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[instrument(skip(db, provider), fields(provider = provider.name()), err)]
pub fn run(db: &Db, provider: &dyn Provider, trace_id: &str) -> Result<Outcome> {
    let started = now();
    let result = run_inner(db, provider, started);
    let finished = now();
    match &result {
        Ok(o) => {
            info!(
                accounts = o.accounts,
                new_txns = o.new_txns,
                updated_txns = o.updated_txns,
                categorised = o.categorised,
                transfer_pairs = o.transfer_pairs,
                provider_errors = o.provider_errors.len(),
                secs = finished - started,
                "sync finished"
            );
            db.record_sync_run(
                trace_id,
                started,
                finished,
                true,
                o.accounts as i64,
                o.new_txns as i64,
                o.updated_txns as i64,
                &o.summary(),
            )?;
        }
        Err(e) => {
            db.record_sync_run(
                trace_id,
                started,
                finished,
                false,
                0,
                0,
                0,
                &format!("{e:#}"),
            )?;
        }
    }
    result
}

fn run_inner(db: &Db, provider: &dyn Provider, started: i64) -> Result<Outcome> {
    let start = match db.last_ok_sync_started()? {
        Some(last) => {
            let s = last - OVERLAP_DAYS * 86_400;
            info!(
                last_ok = last,
                start = s,
                "fetching from {OVERLAP_DAYS} days before the last successful sync"
            );
            s
        }
        None => {
            let s = started - INITIAL_DAYS * 86_400;
            info!(
                start = s,
                "no successful sync yet, fetching the last {INITIAL_DAYS} days"
            );
            s
        }
    };
    let mut out = Outcome::default();
    let windows = windows(start, started);
    info!(
        count = windows.len(),
        "fetching in windows of at most {WINDOW_DAYS} days"
    );
    for (i, (from, to)) in windows.iter().enumerate() {
        let fetched = provider.fetch(*from, *to)?;
        debug!(window = i, from, to = ?to, accounts = fetched.accounts.len(), "window fetched");
        for e in fetched.errors {
            if !out.provider_errors.contains(&e) {
                out.provider_errors.push(e);
            }
        }
        let tx = db.conn.unchecked_transaction()?;
        for c in &fetched.connections {
            db.upsert_connection(&c.id, &c.name, c.org_id.as_deref(), c.org_url.as_deref())?;
        }
        let mut accounts = 0;
        for a in &fetched.accounts {
            if i == 0 && a.currency != "USD" {
                warn!(account = %a.name, currency = %a.currency, "account is not in USD; totals add it without conversion");
            }
            let id = db.upsert_account(
                provider.name(),
                &a.conn_id,
                &a.id,
                &a.name,
                &a.org,
                &a.currency,
                a.balance_cents,
                a.balance_at,
            )?;
            accounts += 1;
            for t in &a.transactions {
                let new = NewTxn {
                    remote_id: &t.id,
                    posted: t.posted,
                    transacted_at: t.transacted_at,
                    amount_cents: t.amount_cents,
                    description: &t.description,
                    payee: t.payee.as_deref(),
                    memo: t.memo.as_deref(),
                };
                match db.upsert_transaction(id, &new, started)? {
                    Upsert::Inserted => out.new_txns += 1,
                    Upsert::Updated => out.updated_txns += 1,
                    Upsert::Unchanged => {}
                }
            }
        }
        tx.commit()?;
        out.accounts = out.accounts.max(accounts);
    }

    out.categorised = rules::apply(db)?.assigned;
    out.transfer_pairs = rules::detect_transfers(db)?.pairs;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Fetched, RemoteAccount, RemoteTxn};
    use std::cell::Cell;

    struct Fake {
        calls: Cell<usize>,
        last_start: Cell<i64>,
    }

    impl Provider for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn fetch(&self, start: i64, _end: Option<i64>) -> Result<Fetched> {
            self.calls.set(self.calls.get() + 1);
            self.last_start.set(start);
            Ok(Fetched {
                connections: vec![],
                accounts: vec![RemoteAccount {
                    conn_id: "c".into(),
                    id: "a".into(),
                    name: "Checking".into(),
                    org: "Bank".into(),
                    currency: "USD".into(),
                    balance_cents: 1_000,
                    balance_at: now(),
                    transactions: vec![RemoteTxn {
                        id: "t".into(),
                        posted: now(),
                        transacted_at: None,
                        amount_cents: -100,
                        description: "X".into(),
                        payee: None,
                        memo: None,
                    }],
                }],
                errors: vec!["con.auth: reauth".into()],
            })
        }
    }

    #[test]
    fn windows_cover_range_without_gaps() {
        let day = 86_400;
        assert_eq!(windows(0, 10 * day), vec![(0, None)]);
        let w = windows(0, 89 * day);
        assert_eq!(w, vec![(0, Some(45 * day)), (45 * day, None)]);
        let w = windows(0, 91 * day);
        assert_eq!(w.len(), 3);
        assert_eq!(w[1].1, Some(90 * day));
    }

    #[test]
    fn second_sync_is_idempotent_and_uses_overlap_window() {
        let db = Db::open_in_memory().unwrap();
        let p = Fake {
            calls: Cell::new(0),
            last_start: Cell::new(0),
        };
        let o = run(&db, &p, "trace1").unwrap();
        assert_eq!((o.accounts, o.new_txns), (1, 1));
        // 89 days → two windows; the fake returns the same txn both times, upserted once.
        assert_eq!(p.calls.get(), 2);
        let first_start = p.last_start.get();
        assert!(now() - first_start <= WINDOW_DAYS * 86_400 + 5);
        let o = run(&db, &p, "trace2").unwrap();
        assert_eq!((o.new_txns, o.updated_txns), (0, 0));
        assert!(now() - p.last_start.get() <= OVERLAP_DAYS * 86_400 + 5);
        let last = db.last_sync().unwrap().unwrap();
        assert_eq!(last.trace_id, "trace2");
        assert!(last.message.contains("con.auth"));
    }
}
