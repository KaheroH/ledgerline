//! One sync: fetch from the provider, upsert into SQLite, then re-run rules and transfer
//! detection. Every run is recorded in `sync_runs` with its trace ID, success or not.

use color_eyre::eyre::Result;
use tracing::{debug, info, instrument, warn};

use crate::{
    db::{Db, NewTxn, Upsert},
    provider::{Fetched, Provider},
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

/// SimpleFIN Bridge asks for "24 requests or fewer per day" and disables access tokens that go
/// well past it. A backfill stops once runs in the last 24 hours have made this many, leaving
/// room for the timer's daily sync.
pub const DAILY_REQUEST_BUDGET: usize = 20;
/// A backfill stops after this many windows in a row return no transactions in their range.
pub const BACKFILL_EMPTY_STOP: usize = 2;

#[derive(Debug, Default, Clone)]
pub struct Outcome {
    pub accounts: usize,
    pub new_txns: usize,
    pub updated_txns: usize,
    pub categorised: usize,
    pub transfer_pairs: usize,
    pub requests: usize,
    pub provider_errors: Vec<String>,
}

impl Outcome {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "{} accounts, {} new, {} updated, {} categorised by rules, {} transfer pairs, {} requests",
            self.accounts,
            self.new_txns,
            self.updated_txns,
            self.categorised,
            self.transfer_pairs,
            self.requests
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

fn day(ts: i64) -> String {
    crate::report::local_date(ts).to_string()
}

/// Run `f`, then record it in `sync_runs` as `kind`, whether it succeeded or not.
fn recorded<T>(
    db: &Db,
    kind: &str,
    trace_id: &str,
    f: impl FnOnce(i64, &mut Outcome) -> Result<T>,
) -> Result<(T, Outcome)> {
    let started = now();
    let mut out = Outcome::default();
    let result = f(started, &mut out);
    let finished = now();
    match &result {
        Ok(_) => {
            info!(
                kind,
                accounts = out.accounts,
                new_txns = out.new_txns,
                updated_txns = out.updated_txns,
                categorised = out.categorised,
                transfer_pairs = out.transfer_pairs,
                requests = out.requests,
                provider_errors = out.provider_errors.len(),
                secs = finished - started,
                "run finished"
            );
            db.record_sync_run(
                kind,
                out.requests,
                trace_id,
                started,
                finished,
                true,
                out.accounts as i64,
                out.new_txns as i64,
                out.updated_txns as i64,
                &out.summary(),
            )?;
        }
        Err(e) => {
            db.record_sync_run(
                kind,
                out.requests,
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
    result.map(|v| (v, out))
}

#[instrument(skip(db, provider), fields(provider = provider.name()), err)]
pub fn run(db: &Db, provider: &dyn Provider, trace_id: &str) -> Result<Outcome> {
    recorded(db, "sync", trace_id, |started, out| {
        run_inner(db, provider, started, out)
    })
    .map(|((), o)| o)
}

fn run_inner(db: &Db, provider: &dyn Provider, started: i64, out: &mut Outcome) -> Result<()> {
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
    let windows = windows(start, started);
    info!(
        count = windows.len(),
        "fetching in windows of at most {WINDOW_DAYS} days"
    );
    for (i, (from, to)) in windows.iter().enumerate() {
        out.requests += 1;
        let fetched = provider.fetch(*from, *to)?;
        debug!(window = i, from, to = ?to, accounts = fetched.accounts.len(), "window fetched");
        store(
            db,
            provider.name(),
            fetched,
            started,
            i == 0,
            out,
            *from,
            *to,
        )?;
    }
    out.categorised = rules::apply(db)?.assigned;
    out.transfer_pairs = rules::detect_transfers(db)?.pairs;
    Ok(())
}

/// Upsert one fetched window. Returns how many of its transactions were posted inside
/// `[from, to)`: the bridge may return some outside it.
#[allow(clippy::too_many_arguments)]
fn store(
    db: &Db,
    provider: &str,
    fetched: Fetched,
    started: i64,
    first: bool,
    out: &mut Outcome,
    from: i64,
    to: Option<i64>,
) -> Result<usize> {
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
    let mut in_range = 0;
    for a in &fetched.accounts {
        if first && a.currency != "USD" {
            warn!(account = %a.name, currency = %a.currency, "account is not in USD; totals add it without conversion");
        }
        let id = db.upsert_account(
            provider,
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
            if t.posted >= from && to.is_none_or(|to| t.posted < to) {
                in_range += 1;
            }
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
    Ok(in_range)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// `BACKFILL_EMPTY_STOP` windows in a row had nothing, the oldest starting here.
    Empty { before: i64 },
    /// Reached the `--since` date.
    Since,
    /// Runs in the last 24 hours have used the daily budget.
    Budget { used: usize },
    /// The bridge returned an error that mentions a quota, limit or rate.
    ProviderLimit(String),
}

#[derive(Debug, Clone)]
pub struct Backfill {
    pub stop: Stop,
    /// Each account's oldest stored transaction after the run.
    pub oldest: Vec<(String, i64)>,
}

impl Backfill {
    pub fn summary(&self, o: &Outcome) -> String {
        let stop = match &self.stop {
            Stop::Empty { before } => format!(
                "stopped: {BACKFILL_EMPTY_STOP} empty windows back to {}",
                day(*before)
            ),
            Stop::Since => "stopped: reached --since".into(),
            Stop::Budget { used } => format!(
                "stopped: {used} requests in the last 24h (budget {DAILY_REQUEST_BUDGET}); run again later to continue"
            ),
            Stop::ProviderLimit(e) => format!("stopped: provider reported a limit: {e}"),
        };
        let oldest = self
            .oldest
            .iter()
            .map(|(a, ts)| format!("{a} {}", day(*ts)))
            .collect::<Vec<_>>()
            .join(", ");
        format!("backfill: {}; {stop}; oldest: {oldest}", o.summary())
    }
}

/// Walk backwards from the oldest stored transaction in `WINDOW_DAYS` windows until
/// `BACKFILL_EMPTY_STOP` empty windows in a row, `since`, the daily request budget, or a limit
/// error from the provider. Re-runnable: each run starts where the stored history ends.
#[instrument(skip(db, provider), fields(provider = provider.name()), err)]
pub fn backfill(
    db: &Db,
    provider: &dyn Provider,
    trace_id: &str,
    since: Option<i64>,
) -> Result<(Backfill, Outcome)> {
    recorded(db, "backfill", trace_id, |started, out| {
        let used_before = db.requests_since(started - 86_400)?;
        let mut edge = db.oldest_posted()?.unwrap_or(started);
        info!(edge, used_before, since = ?since, "backfilling from the oldest stored transaction");
        let step = WINDOW_DAYS * 86_400;
        let mut empty = 0;
        let stop = loop {
            if since.is_some_and(|s| edge <= s) {
                info!(edge, "stopping because the --since date is reached");
                break Stop::Since;
            }
            let used = used_before + out.requests;
            if used >= DAILY_REQUEST_BUDGET {
                warn!(
                    used,
                    budget = DAILY_REQUEST_BUDGET,
                    "stopping because the daily request budget is used up"
                );
                break Stop::Budget { used };
            }
            let from = since.map_or(edge - step, |s| (edge - step).max(s));
            out.requests += 1;
            let fetched = provider.fetch(from, Some(edge))?;
            let errors_before = out.provider_errors.len();
            let n = store(
                db,
                provider.name(),
                fetched,
                started,
                false,
                out,
                from,
                Some(edge),
            )?;
            debug!(from, to = edge, in_range = n, "backfill window stored");
            if let Some(e) = out.provider_errors[errors_before..].iter().find(|e| {
                let l = e.to_lowercase();
                ["quota", "limit", "rate", "too many"]
                    .iter()
                    .any(|w| l.contains(w))
            }) {
                warn!(error = %e, "stopping because the provider reported a limit");
                break Stop::ProviderLimit(e.clone());
            }
            empty = if n == 0 { empty + 1 } else { 0 };
            edge = from;
            if empty >= BACKFILL_EMPTY_STOP {
                info!(
                    before = edge,
                    "stopping because {BACKFILL_EMPTY_STOP} windows in a row were empty"
                );
                break Stop::Empty { before: edge };
            }
        };
        out.categorised = rules::apply(db)?.assigned;
        out.transfer_pairs = rules::detect_transfers(db)?.pairs;
        let oldest = db.oldest_per_account()?;
        for (account, ts) in &oldest {
            info!(%account, oldest = %day(*ts), "oldest stored transaction after backfill");
        }
        Ok(Backfill { stop, oldest })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{RemoteAccount, RemoteTxn};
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

    /// Serves one transaction a day for `history_days` back from now, inside the requested
    /// range, plus `error` on every response.
    struct History {
        history_days: i64,
        error: Option<String>,
        calls: Cell<usize>,
    }

    impl Provider for History {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn fetch(&self, start: i64, end: Option<i64>) -> Result<Fetched> {
            self.calls.set(self.calls.get() + 1);
            let n = now();
            let end = end.unwrap_or(n);
            let transactions = (0..self.history_days)
                .map(|d| n - d * 86_400 - 60)
                .filter(|&p| p >= start && p < end)
                .map(|p| RemoteTxn {
                    id: format!("t{p}"),
                    posted: p,
                    transacted_at: None,
                    amount_cents: -100,
                    description: "X".into(),
                    payee: None,
                    memo: None,
                })
                .collect();
            Ok(Fetched {
                connections: vec![],
                accounts: vec![RemoteAccount {
                    conn_id: "c".into(),
                    id: "a".into(),
                    name: "Checking".into(),
                    org: "Bank".into(),
                    currency: "USD".into(),
                    balance_cents: 0,
                    balance_at: n,
                    transactions,
                }],
                errors: self.error.iter().cloned().collect(),
            })
        }
    }

    fn history(days: i64, error: Option<&str>) -> History {
        History {
            history_days: days,
            error: error.map(String::from),
            calls: Cell::new(0),
        }
    }

    #[test]
    fn backfill_walks_back_until_empty_windows_and_keeps_sync_start() {
        let db = Db::open_in_memory().unwrap();
        let p = history(200, None);
        run(&db, &p, "s1").unwrap(); // 89 days, 2 requests
        let sync_start = db.last_ok_sync_started().unwrap().unwrap();
        let (b, o) = backfill(&db, &p, "b1", None).unwrap();
        // 89 → 200 days needs 3 windows, then 2 empty ones.
        assert_eq!(o.requests, 5);
        assert_eq!(o.new_txns, 200 - 89);
        assert!(matches!(b.stop, Stop::Empty { .. }));
        let oldest = b.oldest[0].1;
        assert!((now() - oldest) / 86_400 == 199, "oldest is day 199");
        assert_eq!(db.requests_since(0).unwrap(), 7);
        // A backfill never moves the next sync's start.
        assert_eq!(db.last_ok_sync_started().unwrap(), Some(sync_start));
        assert_eq!(db.last_sync().unwrap().unwrap().kind, "backfill");
    }

    #[test]
    fn backfill_respects_since_budget_and_provider_limits() {
        let db = Db::open_in_memory().unwrap();
        let p = history(2000, None);
        run(&db, &p, "s1").unwrap();
        let since = now() - 120 * 86_400;
        let (b, o) = backfill(&db, &p, "b1", Some(since)).unwrap();
        assert_eq!(b.stop, Stop::Since);
        assert_eq!(o.requests, 1, "89 → 120 days is one clipped window");
        assert!(b.oldest[0].1 >= since);

        // 2 + 1 requests used so far; the budget stops the next run at 20.
        let (b, o) = backfill(&db, &p, "b2", None).unwrap();
        assert_eq!(
            b.stop,
            Stop::Budget {
                used: DAILY_REQUEST_BUDGET
            }
        );
        assert_eq!(o.requests, DAILY_REQUEST_BUDGET - 3);
        let (b, o) = backfill(&db, &p, "b3", None).unwrap();
        assert_eq!(
            (b.stop, o.requests),
            (
                Stop::Budget {
                    used: DAILY_REQUEST_BUDGET
                },
                0
            )
        );

        let db = Db::open_in_memory().unwrap();
        let p = history(2000, Some("gen.api: Daily request quota nearly reached"));
        let (b, o) = backfill(&db, &p, "b1", None).unwrap();
        assert!(matches!(b.stop, Stop::ProviderLimit(_)));
        assert_eq!(o.requests, 1);
    }
}
