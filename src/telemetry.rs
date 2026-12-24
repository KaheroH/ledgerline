//! Logging: JSON lines to a daily rolling file under `$XDG_STATE_HOME/ledgerline/logs`, never
//! stdout (the TUI owns the terminal). A flowmap layer feeds the in-app data-flow view.
//!
//! Every user action runs inside an `action` span carrying a `trace_id`. The systemd sync reads
//! `LEDGERLINE_TRACE_ID` if the caller set one, so a trace can continue across processes.

use std::{
    fmt::Write as _,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Local};
use color_eyre::eyre::{Context as _, Result};
use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
};
use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{EnvFilter, Layer, layer::Context, prelude::*, registry::LookupSpan};

pub fn new_trace_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// Run `f` as one user action on this thread: fresh (or given) trace ID, an `action` span.
pub fn action<T>(name: &'static str, trace_id: Option<String>, f: impl FnOnce(&str) -> T) -> T {
    let id = trace_id.unwrap_or_else(new_trace_id);
    let span = tracing::info_span!("action", action = name, trace_id = %id);
    let _enter = span.enter();
    tracing::debug!("action started");
    f(&id)
}

/// The last WARN or ERROR ledgerline itself emitted, for the status bar.
#[derive(Clone, Debug)]
pub struct StatusLine {
    pub level: Level,
    pub at: DateTime<Local>,
    pub text: String,
}

#[derive(Clone, Default)]
pub struct StatusSink(Arc<Mutex<Option<StatusLine>>>);

impl StatusSink {
    pub fn get(&self) -> Option<StatusLine> {
        self.0.lock().ok().and_then(|g| g.clone())
    }
}

struct StatusLayer {
    sink: StatusSink,
}

#[derive(Default)]
struct FlatVisitor {
    message: String,
    fields: String,
}

impl Visit for FlatVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.fields, " {}={value}", field.name());
        }
    }
}

impl<S> Layer<S> for StatusLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        // tracing orders ERROR < WARN < INFO, so "> WARN" means INFO and below.
        if *meta.level() > Level::WARN || !meta.target().starts_with("ledgerline") {
            return;
        }
        let mut v = FlatVisitor::default();
        event.record(&mut v);
        if let Ok(mut g) = self.sink.0.lock() {
            *g = Some(StatusLine {
                level: *meta.level(),
                at: Local::now(),
                text: format!("{}{}", v.message, v.fields),
            });
        }
    }
}

pub fn state_dir() -> PathBuf {
    dirs::state_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("ledgerline")
}

/// Components for the flow view, columns left to right in the direction data moves.
pub fn topology() -> flowmap::Topology {
    flowmap::Topology::new("ledgerline")
        .column("Input")
        // main.rs logs under the bare crate target; longest prefix wins, so this only gets those.
        .node("cli", "CLI", &["ledgerline"])
        // `action` spans (one per user action, carrying trace_id) are opened here.
        .node("actions", "Actions", &["ledgerline::telemetry"])
        .node("ui", "TUI", &["ledgerline::app", "ledgerline::ui"])
        .column("Work")
        // Loads ~/.config/theme/palette.toml and reloads it on change; spans carry peer = "theme_file".
        .node("palette", "Theme", &["palette"])
        .node("sync", "Sync", &["ledgerline::sync"])
        .node("rules", "Rules", &["ledgerline::rules"])
        .node("provider", "SimpleFIN client", &["ledgerline::provider"])
        .column("Store")
        .node("db", "Database", &["ledgerline::db"])
        .column("External")
        .node("simplefin", "SimpleFIN bridge", &[])
        .node("sqlite", "SQLite file", &[])
        .node("theme_file", "Theme file", &[])
}

pub struct Telemetry {
    pub _guard: WorkerGuard,
    pub status: StatusSink,
    pub flow: flowmap::Flow,
    pub dir: PathBuf,
}

/// Filter from `LEDGERLINE_LOG` (EnvFilter syntax), default `info,ledgerline=debug`.
pub fn init() -> Result<Telemetry> {
    let dir = state_dir().join("logs");
    std::fs::create_dir_all(&dir)
        .wrap_err_with(|| format!("creating log dir {}", dir.display()))?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("ledgerline")
        .filename_suffix("jsonl")
        .max_log_files(14)
        .build(&dir)
        .wrap_err("building rolling file appender")?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let filter = || {
        EnvFilter::try_from_env("LEDGERLINE_LOG")
            .unwrap_or_else(|_| EnvFilter::new("info,ledgerline=debug"))
    };
    let status = StatusSink::default();
    let (flow_layer, flow) = flowmap::layer(&topology());

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_current_span(true)
                .with_span_list(true)
                .with_writer(writer)
                .with_filter(filter()),
        )
        .with(flow_layer.with_filter(filter()))
        .with(
            StatusLayer {
                sink: status.clone(),
            }
            .with_filter(filter()),
        )
        .with(tracing_error::ErrorLayer::default())
        .try_init()
        .wrap_err("installing tracing subscriber")?;

    Ok(Telemetry {
        _guard: guard,
        status,
        flow,
        dir,
    })
}
