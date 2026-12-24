//! SQLite store. One file owns everything: accounts, transactions, categories, rules, budgets
//! and the sync history. Schema changes go through `PRAGMA user_version` migrations.

use std::path::Path;

use color_eyre::eyre::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension as _, params};
use tracing::{debug, info, instrument};

const MIGRATIONS: &[&str] = &[
    // 1: initial schema
    r#"
    CREATE TABLE connections (
        id      TEXT PRIMARY KEY,
        name    TEXT NOT NULL,
        org_id  TEXT,
        org_url TEXT
    );
    CREATE TABLE accounts (
        id            INTEGER PRIMARY KEY,
        provider      TEXT NOT NULL,
        conn_id       TEXT NOT NULL,
        remote_id     TEXT NOT NULL,
        name          TEXT NOT NULL,
        org           TEXT NOT NULL,
        currency      TEXT NOT NULL,
        balance_cents INTEGER NOT NULL,
        balance_at    INTEGER NOT NULL,
        UNIQUE (provider, conn_id, remote_id)
    );
    CREATE TABLE balances (
        account_id    INTEGER NOT NULL REFERENCES accounts(id),
        day           TEXT NOT NULL,
        balance_cents INTEGER NOT NULL,
        PRIMARY KEY (account_id, day)
    );
    CREATE TABLE categories (
        id   INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE
    );
    CREATE TABLE transactions (
        id              INTEGER PRIMARY KEY,
        account_id      INTEGER NOT NULL REFERENCES accounts(id),
        remote_id       TEXT NOT NULL,
        posted          INTEGER NOT NULL,
        transacted_at   INTEGER,
        amount_cents    INTEGER NOT NULL,
        description     TEXT NOT NULL,
        payee           TEXT,
        memo            TEXT,
        category_id     INTEGER REFERENCES categories(id) ON DELETE SET NULL,
        category_source TEXT CHECK (category_source IN ('rule', 'manual')),
        transfer        INTEGER NOT NULL DEFAULT 0,
        transfer_source TEXT CHECK (transfer_source IN ('auto', 'manual')),
        first_seen      INTEGER NOT NULL,
        UNIQUE (account_id, remote_id)
    );
    CREATE INDEX transactions_posted ON transactions(posted);
    CREATE TABLE rules (
        id          INTEGER PRIMARY KEY,
        position    INTEGER NOT NULL,
        pattern     TEXT NOT NULL,
        category_id INTEGER NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
        created     INTEGER NOT NULL
    );
    CREATE TABLE budgets (
        category_id   INTEGER PRIMARY KEY REFERENCES categories(id) ON DELETE CASCADE,
        monthly_cents INTEGER NOT NULL CHECK (monthly_cents >= 0)
    );
    CREATE TABLE sync_runs (
        id           INTEGER PRIMARY KEY,
        trace_id     TEXT NOT NULL,
        started      INTEGER NOT NULL,
        finished     INTEGER NOT NULL,
        ok           INTEGER NOT NULL,
        accounts     INTEGER NOT NULL,
        new_txns     INTEGER NOT NULL,
        updated_txns INTEGER NOT NULL,
        message      TEXT NOT NULL
    );
    "#,
    // 2: transfer categories for databases seeded before they existed. A fresh database has no
    // categories yet at this point and gets them from DEFAULT_CATEGORIES instead.
    r#"
    INSERT OR IGNORE INTO categories (name)
    SELECT name FROM (SELECT 'Transfer:Savings' AS name UNION ALL SELECT 'Transfer:Credit card')
    WHERE EXISTS (SELECT 1 FROM categories);
    "#,
    // 3: backfill runs share sync_runs; `requests` feeds the daily request budget.
    r#"
    ALTER TABLE sync_runs ADD COLUMN kind TEXT NOT NULL DEFAULT 'sync'
        CHECK (kind IN ('sync', 'backfill'));
    ALTER TABLE sync_runs ADD COLUMN requests INTEGER NOT NULL DEFAULT 0;
    "#,
];

/// Seeded on first open so the category picker isn't empty. Names starting with "Income" count
/// as income, names starting with "Transfer" as transfers, and everything else as spending.
const DEFAULT_CATEGORIES: &[&str] = &[
    "Income:Salary",
    "Income:Other",
    "Expenses:Groceries",
    "Expenses:Dining",
    "Expenses:Housing",
    "Expenses:Utilities",
    "Expenses:Transport",
    "Expenses:Shopping",
    "Expenses:Health",
    "Expenses:Entertainment",
    "Expenses:Subscriptions",
    "Expenses:Fees",
    "Expenses:Other",
    "Transfer:Savings",
    "Transfer:Credit card",
];

pub fn is_income(category: &str) -> bool {
    category.starts_with("Income")
}

pub fn is_transfer_category(category: &str) -> bool {
    category.starts_with("Transfer")
}

pub struct Db {
    pub conn: Connection,
}

#[derive(Debug, Clone)]
pub struct Account {
    pub id: i64,
    pub name: String,
    pub org: String,
    pub currency: String,
    pub balance_cents: i64,
    pub balance_at: i64,
}

#[derive(Debug, Clone)]
pub struct Txn {
    pub id: i64,
    pub account_id: i64,
    pub account: String,
    pub posted: i64,
    pub amount_cents: i64,
    pub description: String,
    pub payee: Option<String>,
    pub memo: Option<String>,
    pub category_id: Option<i64>,
    pub category: Option<String>,
    pub category_source: Option<String>,
    pub transfer: bool,
    pub transfer_source: Option<String>,
}

impl Txn {
    /// What rules match against: description, payee and memo joined by spaces.
    pub fn match_text(&self) -> String {
        let mut s = self.description.clone();
        for extra in [&self.payee, &self.memo].into_iter().flatten() {
            s.push(' ');
            s.push_str(extra);
        }
        s
    }

    /// A transfer either by its flag (auto-detected pair or `t`) or by its category.
    pub fn is_transfer(&self) -> bool {
        self.transfer || self.transfer_by_category()
    }

    pub fn transfer_by_category(&self) -> bool {
        self.category.as_deref().is_some_and(is_transfer_category)
    }
}

/// A transaction as the provider reports it, before it has an id here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTxn<'a> {
    pub remote_id: &'a str,
    pub posted: i64,
    pub transacted_at: Option<i64>,
    pub amount_cents: i64,
    pub description: &'a str,
    pub payee: Option<&'a str>,
    pub memo: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct Category {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub id: i64,
    pub position: i64,
    pub pattern: String,
    pub category_id: i64,
    pub category: String,
}

#[derive(Debug, Clone)]
pub struct SyncRun {
    pub kind: String,
    pub trace_id: String,
    pub finished: i64,
    pub ok: bool,
    pub accounts: i64,
    pub new_txns: i64,
    pub updated_txns: i64,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upsert {
    Inserted,
    Updated,
    Unchanged,
}

const TXN_SELECT: &str =
    "SELECT t.id, t.account_id, a.name, t.posted, t.amount_cents, t.description,
        t.category_id, c.name, t.category_source, t.transfer, t.transfer_source, t.payee, t.memo
     FROM transactions t
     JOIN accounts a ON a.id = t.account_id
     LEFT JOIN categories c ON c.id = t.category_id";

fn txn_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Txn> {
    Ok(Txn {
        id: r.get(0)?,
        account_id: r.get(1)?,
        account: r.get(2)?,
        posted: r.get(3)?,
        amount_cents: r.get(4)?,
        description: r.get(5)?,
        payee: r.get(11)?,
        memo: r.get(12)?,
        category_id: r.get(6)?,
        category: r.get(7)?,
        category_source: r.get(8)?,
        transfer: r.get::<_, i64>(9)? != 0,
        transfer_source: r.get(10)?,
    })
}

impl Db {
    #[instrument(skip_all, fields(path = %path.display(), peer = "sqlite"), err)]
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).wrap_err_with(|| format!("creating {}", dir.display()))?;
        }
        let conn =
            Connection::open(path).wrap_err_with(|| format!("opening {}", path.display()))?;
        // WAL so the TUI can read while the timer's sync writes.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let db = Self { conn };
        db.migrate()?;
        db.seed_categories()?;
        Ok(db)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Self { conn };
        db.migrate()?;
        db.seed_categories()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let current: usize = self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
            let version = i + 1;
            info!(
                from = current,
                to = version,
                "applying migration because user_version is behind"
            );
            let tx = self.conn.unchecked_transaction()?;
            tx.execute_batch(sql)
                .wrap_err_with(|| format!("migration {version}"))?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn seed_categories(&self) -> Result<()> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM categories", [], |r| r.get(0))?;
        if n == 0 {
            info!(
                count = DEFAULT_CATEGORIES.len(),
                "seeding default categories because the table is empty"
            );
            for name in DEFAULT_CATEGORIES {
                self.conn
                    .execute("INSERT INTO categories (name) VALUES (?1)", [name])?;
            }
        }
        Ok(())
    }

    // ---- sync writes ----

    pub fn upsert_connection(
        &self,
        id: &str,
        name: &str,
        org_id: Option<&str>,
        org_url: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO connections (id, name, org_id, org_url) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET name = excluded.name, org_id = excluded.org_id, org_url = excluded.org_url",
            params![id, name, org_id, org_url],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_account(
        &self,
        provider: &str,
        conn_id: &str,
        remote_id: &str,
        name: &str,
        org: &str,
        currency: &str,
        balance_cents: i64,
        balance_at: i64,
    ) -> Result<i64> {
        let id = self.conn.query_row(
            "INSERT INTO accounts (provider, conn_id, remote_id, name, org, currency, balance_cents, balance_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (provider, conn_id, remote_id) DO UPDATE SET
                name = excluded.name, org = excluded.org, currency = excluded.currency,
                balance_cents = excluded.balance_cents, balance_at = excluded.balance_at
             RETURNING id",
            params![provider, conn_id, remote_id, name, org, currency, balance_cents, balance_at],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO balances (account_id, day, balance_cents)
             VALUES (?1, date(?2, 'unixepoch', 'localtime'), ?3)
             ON CONFLICT (account_id, day) DO UPDATE SET balance_cents = excluded.balance_cents",
            params![id, balance_at, balance_cents],
        )?;
        Ok(id)
    }

    /// Insert a new transaction, or refresh the bank-owned fields of a known one. Category and
    /// transfer flags are ours and never touched here.
    pub fn upsert_transaction(&self, account_id: i64, t: &NewTxn<'_>, now: i64) -> Result<Upsert> {
        type Stored = (i64, i64, String, Option<String>, Option<String>);
        let existing: Option<Stored> = self
            .conn
            .query_row(
                "SELECT posted, amount_cents, description, payee, memo FROM transactions WHERE account_id = ?1 AND remote_id = ?2",
                params![account_id, t.remote_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        match existing {
            None => {
                self.conn.execute(
                    "INSERT INTO transactions (account_id, remote_id, posted, transacted_at, amount_cents, description, payee, memo, first_seen)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![account_id, t.remote_id, t.posted, t.transacted_at, t.amount_cents, t.description, t.payee, t.memo, now],
                )?;
                Ok(Upsert::Inserted)
            }
            Some((p, a, d, py, m))
                if p == t.posted
                    && a == t.amount_cents
                    && d == t.description
                    && py.as_deref() == t.payee
                    && m.as_deref() == t.memo =>
            {
                Ok(Upsert::Unchanged)
            }
            Some((p, a, d, _, _)) => {
                debug!(account_id, remote_id = t.remote_id, old_posted = p, posted = t.posted, old_amount = a,
                    amount_cents = t.amount_cents, old_description = %d, description = t.description,
                    "bank changed a known transaction, refreshing its fields");
                self.conn.execute(
                    "UPDATE transactions SET posted = ?3, transacted_at = ?4, amount_cents = ?5, description = ?6, payee = ?7, memo = ?8
                     WHERE account_id = ?1 AND remote_id = ?2",
                    params![account_id, t.remote_id, t.posted, t.transacted_at, t.amount_cents, t.description, t.payee, t.memo],
                )?;
                Ok(Upsert::Updated)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_sync_run(
        &self,
        kind: &str,
        requests: usize,
        trace_id: &str,
        started: i64,
        finished: i64,
        ok: bool,
        accounts: i64,
        new_txns: i64,
        updated_txns: i64,
        message: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sync_runs (trace_id, started, finished, ok, accounts, new_txns, updated_txns, message, kind, requests)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![trace_id, started, finished, ok, accounts, new_txns, updated_txns, message, kind, requests as i64],
        )?;
        Ok(())
    }

    pub fn last_sync(&self) -> Result<Option<SyncRun>> {
        Ok(self
            .conn
            .query_row(
                "SELECT trace_id, finished, ok, accounts, new_txns, updated_txns, message, kind
                 FROM sync_runs ORDER BY id DESC LIMIT 1",
                [],
                |r| {
                    Ok(SyncRun {
                        kind: r.get(7)?,
                        trace_id: r.get(0)?,
                        finished: r.get(1)?,
                        ok: r.get::<_, i64>(2)? != 0,
                        accounts: r.get(3)?,
                        new_txns: r.get(4)?,
                        updated_txns: r.get(5)?,
                        message: r.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    /// Start of the last successful sync, used to pick the next fetch window. Backfills don't
    /// count: they never read the recent end.
    pub fn last_ok_sync_started(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT MAX(started) FROM sync_runs WHERE ok = 1 AND kind = 'sync'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Provider requests made by runs that started at or after `since`.
    pub fn requests_since(&self, since: i64) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(requests), 0) FROM sync_runs WHERE started >= ?1",
            [since],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    pub fn oldest_posted(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT MIN(posted) FROM transactions", [], |r| r.get(0))?)
    }

    /// Each account's oldest stored transaction, by account name.
    pub fn oldest_per_account(&self) -> Result<Vec<(String, i64)>> {
        let mut st = self.conn.prepare(
            "SELECT a.name, MIN(t.posted) FROM transactions t JOIN accounts a ON a.id = t.account_id
             GROUP BY a.id ORDER BY a.org, a.name",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- reads ----

    pub fn accounts(&self) -> Result<Vec<Account>> {
        let mut st = self.conn.prepare(
            "SELECT id, name, org, currency, balance_cents, balance_at FROM accounts ORDER BY org, name",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Account {
                id: r.get(0)?,
                name: r.get(1)?,
                org: r.get(2)?,
                currency: r.get(3)?,
                balance_cents: r.get(4)?,
                balance_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn all_transactions(&self) -> Result<Vec<Txn>> {
        let mut st = self
            .conn
            .prepare(&format!("{TXN_SELECT} ORDER BY t.posted DESC, t.id DESC"))?;
        let rows = st.query_map([], txn_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn categories(&self) -> Result<Vec<Category>> {
        let mut st = self
            .conn
            .prepare("SELECT id, name FROM categories ORDER BY name")?;
        let rows = st.query_map([], |r| {
            Ok(Category {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn rules(&self) -> Result<Vec<Rule>> {
        let mut st = self.conn.prepare(
            "SELECT r.id, r.position, r.pattern, r.category_id, c.name
             FROM rules r JOIN categories c ON c.id = r.category_id ORDER BY r.position, r.id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Rule {
                id: r.get(0)?,
                position: r.get(1)?,
                pattern: r.get(2)?,
                category_id: r.get(3)?,
                category: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// category_id → monthly limit in cents.
    pub fn budgets(&self) -> Result<Vec<(i64, i64)>> {
        let mut st = self
            .conn
            .prepare("SELECT category_id, monthly_cents FROM budgets")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- edits from the TUI ----

    #[instrument(skip(self), fields(peer = "sqlite"), err)]
    pub fn add_category(&self, name: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "INSERT INTO categories (name) VALUES (?1) ON CONFLICT (name) DO UPDATE SET name = name RETURNING id",
            [name],
            |r| r.get(0),
        )?)
    }

    #[instrument(skip(self), fields(peer = "sqlite"), err)]
    pub fn set_category(&self, txn_id: i64, category_id: Option<i64>, source: &str) -> Result<()> {
        let source = category_id.map(|_| source);
        self.conn.execute(
            "UPDATE transactions SET category_id = ?2, category_source = ?3 WHERE id = ?1",
            params![txn_id, category_id, source],
        )?;
        Ok(())
    }

    #[instrument(skip(self), fields(peer = "sqlite"), err)]
    pub fn set_transfer(&self, txn_id: i64, transfer: bool, source: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE transactions SET transfer = ?2, transfer_source = ?3 WHERE id = ?1",
            params![txn_id, transfer, source],
        )?;
        Ok(())
    }

    #[instrument(skip(self), fields(peer = "sqlite"), err)]
    pub fn add_rule(&self, pattern: &str, category_id: i64, now: i64) -> Result<i64> {
        let pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), 0) + 1 FROM rules",
            [],
            |r| r.get(0),
        )?;
        Ok(self.conn.query_row(
            "INSERT INTO rules (position, pattern, category_id, created) VALUES (?1, ?2, ?3, ?4) RETURNING id",
            params![pos, pattern, category_id, now],
            |r| r.get(0),
        )?)
    }

    #[instrument(skip(self), fields(peer = "sqlite"), err)]
    pub fn delete_rule(&self, rule_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM rules WHERE id = ?1", [rule_id])?;
        Ok(())
    }

    /// Swap a rule's position with its neighbour above (`up`) or below.
    #[instrument(skip(self), fields(peer = "sqlite"), err)]
    pub fn move_rule(&self, rule_id: i64, up: bool) -> Result<()> {
        let rules = self.rules()?;
        let Some(i) = rules.iter().position(|r| r.id == rule_id) else {
            return Ok(());
        };
        let j = if up {
            i.checked_sub(1)
        } else {
            Some(i + 1).filter(|&j| j < rules.len())
        };
        let Some(j) = j else { return Ok(()) };
        let tx = self.conn.unchecked_transaction()?;
        // Renumber densely first so equal positions can't make the swap a no-op.
        for (k, r) in rules.iter().enumerate() {
            let pos = if k == i {
                j
            } else if k == j {
                i
            } else {
                k
            };
            tx.execute(
                "UPDATE rules SET position = ?2 WHERE id = ?1",
                params![r.id, pos as i64 + 1],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    #[instrument(skip(self), fields(peer = "sqlite"), err)]
    pub fn set_budget(&self, category_id: i64, monthly_cents: Option<i64>) -> Result<()> {
        match monthly_cents {
            Some(c) => self.conn.execute(
                "INSERT INTO budgets (category_id, monthly_cents) VALUES (?1, ?2)
                 ON CONFLICT (category_id) DO UPDATE SET monthly_cents = excluded.monthly_cents",
                params![category_id, c],
            )?,
            None => self
                .conn
                .execute("DELETE FROM budgets WHERE category_id = ?1", [category_id])?,
        };
        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn transfer_categories_reach_fresh_and_existing_databases() {
        let names = |db: &Db| {
            db.categories()
                .unwrap()
                .into_iter()
                .map(|c| c.name)
                .collect::<Vec<_>>()
        };
        let fresh = Db::open_in_memory().unwrap();
        let n = names(&fresh);
        assert_eq!(
            n.len(),
            DEFAULT_CATEGORIES.len(),
            "fresh db gets every default once"
        );
        assert!(n.contains(&"Transfer:Savings".to_string()));

        // A database seeded under migration 1, with one custom category.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO categories (name) VALUES ('Expenses:Fishing')",
            [],
        )
        .unwrap();
        let old = Db { conn };
        old.migrate().unwrap();
        old.seed_categories().unwrap();
        assert_eq!(
            names(&old),
            [
                "Expenses:Fishing",
                "Transfer:Credit card",
                "Transfer:Savings"
            ]
        );
    }

    pub fn nt<'a>(
        remote_id: &'a str,
        posted: i64,
        amount_cents: i64,
        description: &'a str,
    ) -> NewTxn<'a> {
        NewTxn {
            remote_id,
            posted,
            transacted_at: None,
            amount_cents,
            description,
            payee: None,
            memo: None,
        }
    }

    #[test]
    fn upsert_is_idempotent_and_keeps_our_fields() {
        let db = Db::open_in_memory().unwrap();
        let acct = db
            .upsert_account(
                "simplefin",
                "c1",
                "a1",
                "Checking",
                "Bank",
                "USD",
                10_000,
                1_700_000_000,
            )
            .unwrap();
        assert_eq!(
            db.upsert_transaction(acct, &nt("t1", 1_700_000_000, -500, "COFFEE"), 1)
                .unwrap(),
            Upsert::Inserted
        );
        let txn = db.all_transactions().unwrap()[0].clone();
        let cat = db.categories().unwrap()[0].id;
        db.set_category(txn.id, Some(cat), "manual").unwrap();
        assert_eq!(
            db.upsert_transaction(acct, &nt("t1", 1_700_000_000, -500, "COFFEE"), 2)
                .unwrap(),
            Upsert::Unchanged
        );
        assert_eq!(
            db.upsert_transaction(acct, &nt("t1", 1_700_000_100, -500, "COFFEE SHOP"), 3)
                .unwrap(),
            Upsert::Updated
        );
        let txn = db.all_transactions().unwrap()[0].clone();
        assert_eq!(txn.category_id, Some(cat));
        assert_eq!(txn.description, "COFFEE SHOP");
        // Same remote id in another account is a different transaction.
        let other = db
            .upsert_account(
                "simplefin",
                "c1",
                "a2",
                "Savings",
                "Bank",
                "USD",
                0,
                1_700_000_000,
            )
            .unwrap();
        assert_eq!(
            db.upsert_transaction(other, &nt("t1", 1_700_000_000, 500, "X"), 4)
                .unwrap(),
            Upsert::Inserted
        );
    }

    #[test]
    fn move_rule_swaps_neighbours() {
        let db = Db::open_in_memory().unwrap();
        let cat = db.categories().unwrap()[0].id;
        let a = db.add_rule("a", cat, 0).unwrap();
        let b = db.add_rule("b", cat, 0).unwrap();
        db.move_rule(b, true).unwrap();
        let order: Vec<i64> = db.rules().unwrap().iter().map(|r| r.id).collect();
        assert_eq!(order, vec![b, a]);
        db.move_rule(b, true).unwrap(); // already first: no-op
        let order: Vec<i64> = db.rules().unwrap().iter().map(|r| r.id).collect();
        assert_eq!(order, vec![b, a]);
    }
}
