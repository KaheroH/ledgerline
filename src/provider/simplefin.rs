//! SimpleFIN (https://www.simplefin.org/protocol.html, v2.0.0-draft, with v1 fallbacks).
//!
//! Setup: the user creates a SimpleFIN Token (base64 of a claim URL) at their bridge, `claim`
//! POSTs to it once and gets back an Access URL with Basic Auth credentials embedded. That URL
//! is the only secret; it's never logged, only its host and path.

use std::collections::HashMap;

use base64::Engine as _;
use color_eyre::eyre::{Context as _, Result, bail, eyre};
use serde::Deserialize;
use tracing::{debug, info, instrument, warn};

use super::{Fetched, Provider, RemoteAccount, RemoteConnection, RemoteTxn};
use crate::money::parse_cents;

/// An Access URL split into the request base and its Basic Auth header.
#[derive(Clone)]
pub struct AccessUrl {
    /// scheme://host/path, credentials removed. Safe to log.
    pub base: String,
    auth_header: String,
}

impl std::fmt::Debug for AccessUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessUrl")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl AccessUrl {
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        let (scheme, rest) = raw
            .split_once("://")
            .ok_or_else(|| eyre!("access URL has no scheme"))?;
        if scheme != "https" {
            bail!("access URL must be https (protocol requirement), got {scheme}");
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let (userinfo, host) = authority.rsplit_once('@').ok_or_else(|| {
            eyre!("access URL has no credentials (expected https://user:pass@host/path)")
        })?;
        let token = base64::engine::general_purpose::STANDARD.encode(percent_decode(userinfo));
        Ok(Self {
            base: format!("https://{host}{}", path.trim_end_matches('/')),
            auth_header: format!("Basic {token}"),
        })
    }
}

/// Userinfo may be percent-encoded; Basic Auth wants the raw bytes.
fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// Exchange a SimpleFIN Token for an Access URL. Single use: a second claim gets 403.
#[instrument(skip_all, fields(peer = "simplefin"), err)]
pub fn claim(setup_token: &str) -> Result<String> {
    let cleaned: String = setup_token.chars().filter(|c| !c.is_whitespace()).collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&cleaned))
        .wrap_err("setup token is not base64")?;
    let claim_url = String::from_utf8(decoded).wrap_err("setup token does not decode to text")?;
    if !claim_url.starts_with("https://") {
        bail!("setup token decodes to a non-https URL; refusing to send it");
    }
    let host = claim_url.split('/').nth(2).unwrap_or("?").to_string();
    info!(%host, "claiming SimpleFIN token");
    let agent = agent();
    let mut resp = match agent
        .post(&claim_url)
        .header("Content-Length", "0")
        .send_empty()
    {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(403)) => bail!(
            "claim refused (403): the token doesn't exist or was already used. If you didn't claim it \
             yourself, someone else may have – revoke it at your SimpleFIN bridge"
        ),
        Err(e) => return Err(e).wrap_err("claim request failed"),
    };
    let access = resp
        .body_mut()
        .read_to_string()
        .wrap_err("reading claim response")?;
    AccessUrl::parse(&access).wrap_err("claim response is not a usable access URL")?;
    info!(%host, "claimed access URL");
    Ok(access.trim().to_string())
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(120)))
        .user_agent("ledgerline")
        .build()
        .into()
}

pub struct SimpleFin {
    access: AccessUrl,
    agent: ureq::Agent,
}

impl SimpleFin {
    pub fn new(access: AccessUrl) -> Self {
        Self {
            access,
            agent: agent(),
        }
    }
}

// ---- wire format ----

#[derive(Deserialize)]
struct AccountSet {
    #[serde(default)]
    errlist: Vec<WireError>,
    /// Deprecated in v2, still sent by v1 servers.
    #[serde(default)]
    errors: Vec<String>,
    #[serde(default)]
    connections: Vec<WireConnection>,
    #[serde(default)]
    accounts: Vec<WireAccount>,
}

#[derive(Deserialize)]
struct WireError {
    code: String,
    msg: String,
    #[serde(default)]
    conn_id: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct WireConnection {
    conn_id: String,
    name: String,
    #[serde(default)]
    org_id: Option<String>,
    #[serde(default)]
    org_url: Option<String>,
}

/// v1 accounts carry their institution inline instead of a conn_id.
#[derive(Deserialize)]
struct WireOrg {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default, rename = "sfin-url")]
    sfin_url: Option<String>,
}

#[derive(Deserialize)]
struct WireAccount {
    id: String,
    name: String,
    #[serde(default)]
    conn_id: Option<String>,
    #[serde(default)]
    org: Option<WireOrg>,
    currency: String,
    balance: String,
    #[serde(rename = "balance-date")]
    balance_date: i64,
    #[serde(default)]
    transactions: Vec<WireTxn>,
}

#[derive(Deserialize)]
struct WireTxn {
    id: String,
    posted: i64,
    amount: String,
    description: String,
    #[serde(default)]
    transacted_at: Option<i64>,
    #[serde(default)]
    pending: Option<bool>,
    /// Not in the v2 draft, but SimpleFIN Bridge sends both.
    #[serde(default)]
    payee: Option<String>,
    #[serde(default)]
    memo: Option<String>,
}

/// Only printable text reaches the terminal (the spec asks for sanitising server messages).
fn sanitise(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(300).collect()
}

impl Provider for SimpleFin {
    fn name(&self) -> &'static str {
        "simplefin"
    }

    #[instrument(skip(self), fields(peer = "simplefin", base = %self.access.base), err)]
    fn fetch(&self, start: i64, end: Option<i64>) -> Result<Fetched> {
        let url = format!("{}/accounts", self.access.base);
        let mut req = self
            .agent
            .get(&url)
            .header("Authorization", &self.access.auth_header)
            .query("start-date", start.to_string());
        if let Some(end) = end {
            req = req.query("end-date", end.to_string());
        }
        let mut resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(402)) => {
                bail!("SimpleFIN says payment is required (402): check your bridge subscription")
            }
            Err(ureq::Error::StatusCode(403)) => bail!(
                "SimpleFIN refused the credentials (403): access was revoked or the access URL is wrong. Run `ledgerline claim` with a new token"
            ),
            Err(e) => return Err(e).wrap_err_with(|| format!("GET {url}")),
        };
        let body = resp
            .body_mut()
            .read_to_string()
            .wrap_err("reading /accounts body")?;
        debug!(bytes = body.len(), "received /accounts");
        let set: AccountSet = serde_json::from_str(&body).wrap_err("parsing /accounts JSON")?;
        convert(set)
    }
}

fn convert(set: AccountSet) -> Result<Fetched> {
    let mut out = Fetched::default();
    for e in &set.errlist {
        let scope = match (&e.conn_id, &e.account_id) {
            (Some(c), _) => format!(" (connection {c})"),
            (_, Some(a)) => format!(" (account {a})"),
            _ => String::new(),
        };
        warn!(code = %e.code, conn_id = ?e.conn_id, account_id = ?e.account_id, msg = %sanitise(&e.msg), "SimpleFIN reported a partial error");
        out.errors
            .push(format!("{}{}: {}", e.code, scope, sanitise(&e.msg)));
    }
    for e in &set.errors {
        warn!(msg = %sanitise(e), "SimpleFIN reported an error (v1 errors field)");
        out.errors.push(sanitise(e));
    }

    let names: HashMap<&str, &str> = set
        .connections
        .iter()
        .map(|c| (c.conn_id.as_str(), c.name.as_str()))
        .collect();
    for c in &set.connections {
        out.connections.push(RemoteConnection {
            id: c.conn_id.clone(),
            name: sanitise(&c.name),
            org_id: c.org_id.clone(),
            org_url: c.org_url.clone(),
        });
    }

    for a in set.accounts {
        // v2: conn_id. v1: synthesize one from the inline org so ids stay stable per institution.
        let (conn_id, org) = match (&a.conn_id, &a.org) {
            (Some(c), _) => (
                c.clone(),
                names
                    .get(c.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| c.clone()),
            ),
            (None, Some(o)) => {
                let key = o
                    .sfin_url
                    .clone()
                    .or_else(|| o.domain.clone())
                    .or_else(|| o.name.clone())
                    .unwrap_or_default();
                let name = o
                    .name
                    .clone()
                    .or_else(|| o.domain.clone())
                    .unwrap_or_else(|| "Unknown".into());
                if !out.connections.iter().any(|c| c.id == key) {
                    out.connections.push(RemoteConnection {
                        id: key.clone(),
                        name: sanitise(&name),
                        org_id: None,
                        org_url: o.domain.clone(),
                    });
                }
                (key, name)
            }
            (None, None) => ("unknown".into(), "Unknown".into()),
        };
        let balance_cents =
            parse_cents(&a.balance).wrap_err_with(|| format!("balance of account {}", a.id))?;
        let mut transactions = Vec::with_capacity(a.transactions.len());
        let mut skipped_pending = 0usize;
        for t in a.transactions {
            // Pending ones aren't requested; if a server sends them anyway they're skipped,
            // because their ids can change when they post and would leave duplicates.
            if t.pending.unwrap_or(false) || t.posted == 0 {
                skipped_pending += 1;
                continue;
            }
            let amount_cents = parse_cents(&t.amount)
                .wrap_err_with(|| format!("amount of transaction {} in {}", t.id, a.id))?;
            transactions.push(RemoteTxn {
                id: t.id,
                posted: t.posted,
                transacted_at: t.transacted_at,
                amount_cents,
                description: sanitise(&t.description),
                payee: t.payee.as_deref().map(sanitise).filter(|s| !s.is_empty()),
                memo: t.memo.as_deref().map(sanitise).filter(|s| !s.is_empty()),
            });
        }
        if skipped_pending > 0 {
            debug!(account = %a.id, skipped_pending, "skipped pending transactions because their ids are not stable");
        }
        out.accounts.push(RemoteAccount {
            conn_id,
            id: a.id,
            name: sanitise(&a.name),
            org: sanitise(&org),
            currency: a.currency,
            balance_cents,
            balance_at: a.balance_date,
            transactions,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_url_strips_credentials() {
        let a = AccessUrl::parse("https://demo:s3cr%40t@bridge.simplefin.org/simplefin/").unwrap();
        assert_eq!(a.base, "https://bridge.simplefin.org/simplefin");
        let expected = base64::engine::general_purpose::STANDARD.encode("demo:s3cr@t");
        assert_eq!(a.auth_header, format!("Basic {expected}"));
        assert!(!format!("{a:?}").contains("s3cr"));
        assert!(AccessUrl::parse("http://u:p@host/x").is_err());
        assert!(AccessUrl::parse("https://host/x").is_err());
    }

    #[test]
    fn converts_v2_and_skips_pending() {
        let json = r#"{
          "errlist": [{"code": "con.auth", "msg": "Re-auth needed", "conn_id": "CON-2"}],
          "connections": [{"conn_id": "CON-1", "name": "My Bank", "org_id": "O1", "sfin_url": "https://x"}],
          "accounts": [{
            "id": "ACT-1", "name": "Checking", "conn_id": "CON-1", "currency": "USD",
            "balance": "100.23", "balance-date": 978366153,
            "transactions": [
              {"id": "T1", "posted": 793090572, "amount": "-33293.43", "description": "Uncle Frank's Bait Shop"},
              {"id": "T2", "posted": 0, "amount": "-1.00", "description": "pending", "pending": true}
            ]
          }]
        }"#;
        let f = convert(serde_json::from_str(json).unwrap()).unwrap();
        assert_eq!(f.errors.len(), 1);
        assert!(f.errors[0].contains("CON-2"));
        assert_eq!(f.accounts.len(), 1);
        let a = &f.accounts[0];
        assert_eq!((a.org.as_str(), a.balance_cents), ("My Bank", 10_023));
        assert_eq!(a.transactions.len(), 1);
        assert_eq!(a.transactions[0].amount_cents, -3_329_343);
    }

    #[test]
    fn converts_v1_org() {
        let json = r#"{"errors": [], "accounts": [{
            "org": {"domain": "mybank.com", "sfin-url": "https://sfin.mybank.com", "name": "My Bank"},
            "id": "2930002", "name": "Savings", "currency": "USD", "balance": "100.23",
            "balance-date": 978366153, "transactions": []}]}"#;
        let f = convert(serde_json::from_str(json).unwrap()).unwrap();
        assert_eq!(f.accounts[0].conn_id, "https://sfin.mybank.com");
        assert_eq!(f.accounts[0].org, "My Bank");
        assert_eq!(f.connections.len(), 1);
    }
}
