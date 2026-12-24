//! Bank data providers. Sync only talks to the `Provider` trait, so another aggregator (Teller,
//! Plaid) is a new module here, not a change to sync.

pub mod simplefin;

use color_eyre::eyre::Result;

#[derive(Debug, Clone)]
pub struct RemoteConnection {
    pub id: String,
    pub name: String,
    pub org_id: Option<String>,
    pub org_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteTxn {
    /// Unique within its account only.
    pub id: String,
    pub posted: i64,
    pub transacted_at: Option<i64>,
    /// Positive is money into the account.
    pub amount_cents: i64,
    pub description: String,
    pub payee: Option<String>,
    pub memo: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteAccount {
    pub conn_id: String,
    pub id: String,
    pub name: String,
    pub org: String,
    pub currency: String,
    pub balance_cents: i64,
    pub balance_at: i64,
    pub transactions: Vec<RemoteTxn>,
}

#[derive(Debug, Clone, Default)]
pub struct Fetched {
    pub connections: Vec<RemoteConnection>,
    pub accounts: Vec<RemoteAccount>,
    /// Partial failures the provider reported alongside data, already safe to show.
    pub errors: Vec<String>,
}

pub trait Provider {
    /// Stored with each account, so accounts from different providers never collide.
    fn name(&self) -> &'static str;
    /// Accounts with balances, and transactions posted in `[start, end)` (unix seconds;
    /// `end = None` means up to now).
    fn fetch(&self, start: i64, end: Option<i64>) -> Result<Fetched>;
}
