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
    Sync,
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
        Some(Cmd::Sync) => {
            let trace = std::env::var("LEDGERLINE_TRACE_ID").ok();
            telemetry::action("sync", trace, |trace_id| {
                let db = db::Db::open(&paths.db)?;
                let provider = load_provider(&paths)?;
                match sync::run(&db, &provider, trace_id) {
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
