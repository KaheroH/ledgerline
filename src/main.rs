//! ledgerline: personal finance in the terminal.
//!
//! `ledgerline` opens the TUI, `ledgerline sync` fetches from SimpleFIN (what the timer runs),
//! `ledgerline claim <token>` sets up access once. Data lives in one SQLite file.

mod app;
mod db;
mod money;
mod provider;
mod report;
mod rules;
mod sync;
mod telemetry;
mod ui;

use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _, path::PathBuf};

use clap::{Parser, Subcommand};
use color_eyre::eyre::{Context as _, Result, eyre};
use tracing::{error, info};

use crate::provider::simplefin::{AccessUrl, SimpleFin};

#[derive(Parser)]
#[command(
    version,
    about = "Personal finance TUI: SimpleFIN sync, categories, budgets, net worth"
)]
struct Cli {
    /// Open only the data-flow view of ledgerline's own telemetry.
    #[arg(long)]
    flow: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Exchange a SimpleFIN setup token for an access URL and store it (mode 0600).
    Claim {
        /// The base64 token from your SimpleFIN bridge. Read from stdin when omitted.
        token: Option<String>,
    },
    /// Fetch accounts and transactions, then apply rules and transfer detection.
    Sync {
        /// Print a tend outcome (JSON) instead of the summary, with a follow-up for an
        /// uncategorised inbox and one per category over its budget this month.
        #[arg(long)]
        outcome: bool,
    },
    /// Fetch history older than the oldest stored transaction, 45 days per request, until two
    /// empty windows in a row, --since, or 20 requests in the last 24 hours (SimpleFIN Bridge
    /// asks for at most 24 a day). Run it again later to continue.
    Backfill {
        /// Don't go further back than this date (YYYY-MM-DD).
        #[arg(long)]
        since: Option<chrono::NaiveDate>,
    },
    /// Print where ledgerline keeps its database, access URL and logs.
    Paths,
}

pub struct Paths {
    pub db: PathBuf,
    pub access_url: PathBuf,
}

impl Paths {
    /// `LEDGERLINE_DB` and `LEDGERLINE_ACCESS_URL_FILE` override the XDG defaults (the NixOS
    /// module points the latter at a sops secret if one is configured).
    fn resolve() -> Self {
        let db = std::env::var_os("LEDGERLINE_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::data_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("ledgerline")
                    .join("ledgerline.db")
            });
        let access_url = std::env::var_os("LEDGERLINE_ACCESS_URL_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::config_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("ledgerline")
                    .join("access-url")
            });
        Self { db, access_url }
    }
}

/// The tend type ledgerline's follow-ups get (declared `on = "none"` in the registry).
const FOLLOWUP_TYPE: &str = "ledgerline.attention";

/// A finished sync as a tend outcome: done, plus a follow-up while the inbox holds
/// uncategorised transactions and one per category spending past its budget this month. The
/// inbox key is fixed, so the task stays until the inbox is empty; a budget key holds the
/// category and month, so each month gets its own.
fn tend_outcome(db: &db::Db, summary: String) -> Result<tend::Outcome> {
    let txns = db.all_transactions()?;
    let month = report::Month::now();
    let mut o = tend::Outcome::new(tend::State::Done, summary);
    let inbox = txns.iter().filter(|t| t.category_id.is_none()).count();
    if inbox > 0 {
        o.followups.push(tend::Followup {
            key: "ledgerline:inbox".into(),
            description: "ledgerline: categorise the inbox".into(),
            ty: Some(FOLLOWUP_TYPE.into()),
            project: Some("life.actions.ledgerline".into()),
            annotation: Some(format!("{inbox} uncategorised when this task was made")),
            due: None,
        });
    }
    let limits: std::collections::HashMap<i64, i64> = db.budgets()?.into_iter().collect();
    for c in report::spending_by_category(&txns, month) {
        let Some(limit) = c.category_id.and_then(|id| limits.get(&id)) else { continue };
        if c.spent_cents > *limit {
            o.followups.push(tend::Followup {
                key: format!("ledgerline:budget:{}:{}", c.category_id.unwrap_or_default(), month.label()),
                description: format!(
                    "ledgerline: {} over budget in {} ({} of {})",
                    c.name,
                    month.label(),
                    money::format_cents(c.spent_cents),
                    money::format_cents(*limit)
                ),
                ty: Some(FOLLOWUP_TYPE.into()),
                project: Some("life.actions.ledgerline".into()),
                annotation: None,
                due: None,
            });
        }
    }
    o.settles = vec![FOLLOWUP_TYPE.into()];
    info!(inbox, followups = o.followups.len(), month = %month.label(), "outcome for tend: inbox and over-budget follow-ups");
    Ok(o)
}

pub fn load_provider(paths: &Paths) -> Result<SimpleFin> {
    let raw = std::fs::read_to_string(&paths.access_url).wrap_err_with(|| {
        format!(
            "reading access URL from {} (run `ledgerline claim <token>` first)",
            paths.access_url.display()
        )
    })?;
    Ok(SimpleFin::new(AccessUrl::parse(&raw)?))
}

fn main() -> Result<()> {
    color_eyre::install()?;
    // ring over aws-lc-rs keeps cmake out of the Nix build. rustls deprecates it only for lacking
    // post-quantum key exchange; SimpleFIN is plain TLS 1.2/1.3 either way.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| eyre!("a rustls crypto provider was already installed"))?;
    let cli = Cli::parse();
    let tel = telemetry::init()?;
    let paths = Paths::resolve();

    match cli.cmd {
        Some(Cmd::Paths) => {
            println!("database    {}", paths.db.display());
            println!("access URL  {}", paths.access_url.display());
            println!("logs        {}", tel.dir.display());
            Ok(())
        }
        Some(Cmd::Claim { token }) => claim(&paths, token),
        Some(Cmd::Sync { outcome }) => {
            // LEDGERLINE_TRACE_ID first (a caller that knows ledgerline), then the tend
            // dispatcher's TEND_TRACE_ID, so a scheduled sync continues the dispatcher's trace.
            let trace = std::env::var("LEDGERLINE_TRACE_ID").ok().or_else(tend::protocol::trace_from_env);
            telemetry::action("sync", trace, |trace_id| {
                let db = db::Db::open(&paths.db)?;
                let provider = load_provider(&paths)?;
                match sync::run(&db, &provider, trace_id) {
                    Ok(o) if outcome => {
                        tend_outcome(&db, o.summary())?.emit();
                        Ok(())
                    }
                    Ok(o) => {
                        println!("{}", o.summary());
                        Ok(())
                    }
                    Err(e) => {
                        error!(error = %format!("{e:#}"), "sync failed");
                        Err(e)
                    }
                }
            })
        }
        Some(Cmd::Backfill { since }) => {
            let trace = std::env::var("LEDGERLINE_TRACE_ID").ok();
            let since = since.map(|d| {
                d.and_hms_opt(0, 0, 0)
                    .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
                    .map_or(0, |t| t.timestamp())
            });
            telemetry::action("backfill", trace, |trace_id| {
                let db = db::Db::open(&paths.db)?;
                let provider = load_provider(&paths)?;
                match sync::backfill(&db, &provider, trace_id, since) {
                    Ok((b, o)) => {
                        println!("{}", b.summary(&o));
                        Ok(())
                    }
                    Err(e) => {
                        error!(error = %format!("{e:#}"), "backfill failed");
                        Err(e)
                    }
                }
            })
        }
        None => {
            info!(db = %paths.db.display(), flow_only = cli.flow, "starting TUI");
            app::run(paths, tel, cli.flow)
        }
    }
}

fn claim(paths: &Paths, token: Option<String>) -> Result<()> {
    telemetry::action("claim", None, |_| {
        let token = match token {
            Some(t) => t,
            None => {
                eprint!("SimpleFIN setup token: ");
                std::io::stderr().flush().ok();
                let mut s = String::new();
                std::io::stdin().read_line(&mut s)?;
                s
            }
        };
        let access = provider::simplefin::claim(&token)?;
        if let Some(dir) = paths.access_url.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&paths.access_url)
            .wrap_err_with(|| format!("writing {}", paths.access_url.display()))?;
        writeln!(f, "{access}")?;
        info!(path = %paths.access_url.display(), "stored access URL");
        println!(
            "Stored the access URL in {} (mode 0600). Run `ledgerline sync` next.",
            paths.access_url.display()
        );
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use crate::db::{Db, NewTxn};

    fn txn<'a>(id: &'a str, posted: i64, cents: i64, desc: &'a str) -> NewTxn<'a> {
        NewTxn { remote_id: id, posted, transacted_at: None, amount_cents: cents, description: desc, payee: None, memo: None }
    }

    /// An uncategorised transaction and an over-budget category each give one follow-up, and
    /// the outcome settles the type so cleared ones get completed.
    #[test]
    fn outcome_lists_inbox_and_budget_followups() {
        let db = Db::open_in_memory().unwrap();
        let acct = db.upsert_account("simplefin", "c1", "a1", "Checking", "Bank", "USD", 10_000, 1).unwrap();
        let now = chrono::Local::now().timestamp();
        db.upsert_transaction(acct, &txn("t1", now, -5_000, "GROCER"), 1).unwrap();
        db.upsert_transaction(acct, &txn("t2", now, -700, "MYSTERY"), 1).unwrap();
        let food = db.add_category("Expenses:Food").unwrap();
        let t1 = db.all_transactions().unwrap().into_iter().find(|t| t.description == "GROCER").unwrap();
        db.set_category(t1.id, Some(food), "manual").unwrap();
        db.set_budget(food, Some(4_000)).unwrap();

        let o = super::tend_outcome(&db, "synced".into()).unwrap();
        assert_eq!(o.state, tend::State::Done);
        assert_eq!(o.settles, ["ledgerline.attention"]);
        let keys: Vec<&str> = o.followups.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys[0], "ledgerline:inbox");
        assert!(keys[1].starts_with(&format!("ledgerline:budget:{food}:")), "{keys:?}");
        assert!(o.followups[1].description.contains("Expenses:Food over budget"), "{}", o.followups[1].description);
        assert_eq!(o.followups[0].annotation.as_deref(), Some("1 uncategorised when this task was made"));
    }
}
