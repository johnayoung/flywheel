#![cfg_attr(not(unix), allow(dead_code))]

pub mod account_cli;
pub mod accounts;
pub mod activity;
pub mod activity_cli;
pub mod agent;
pub mod agent_handoff;
pub mod agent_handoff_cli;
pub mod agentlog;
pub mod artifacts;
mod artifacts_cli;
pub mod attach;
pub mod audit;
pub mod auth;
pub mod autopilot;
pub mod autopilot_cli;
pub mod broadcast;
pub mod broadcast_cli;
pub mod browser;
pub mod budget;
mod budget_cli;
mod capture_cli;
mod change_cli;
pub mod changes;
pub mod check;
pub mod cli;
pub mod close;
mod close_cli;
pub mod commands;
pub mod commands_cli;
pub mod config;
pub mod config_cli;
pub mod conversations;
pub mod daemon;
pub mod detect;
pub mod digest;
pub mod digest_cli;
pub mod doctor;
mod drive_cli;
pub mod endpoint;
pub mod eventlog;
pub mod fanout;
pub mod fanout_cli;
pub mod files;
mod fleet_cli;
pub mod flock;
pub mod flywheel;
pub mod fsbrowse;
pub mod gate;
pub mod git;
#[cfg(unix)]
pub mod handoff;
pub mod holds;
mod holds_cli;
pub mod hub;
mod insights_cli;
mod label_cli;
pub mod labels;
pub mod layout;
mod lease_cli;
pub mod leases;
pub mod leftovers;
pub mod lifecycle;
mod loop_cli;
pub mod loops;
pub mod machine_cli;
pub mod machines;
pub mod map;
mod map_cli;
pub mod models;
mod models_cli;
pub mod needs;
mod needs_cli;
pub mod net;
pub mod notify;
pub mod paths;
pub mod peers;
pub mod perms;
pub mod perms_cli;
pub mod plugin_cli;
pub mod plugins;
pub mod pr;
pub mod pr_cli;
pub mod procs;
pub mod pty;
pub mod queue;
pub mod queue_cli;
pub mod record;
pub mod reference;
pub mod remote;
pub mod replies;
pub mod report;
pub mod reports;
pub mod restore;
pub mod review;
pub mod review_cli;
pub mod reviews;
pub mod rulings;
mod rulings_cli;
pub mod script;
pub mod search;
pub mod search_cli;
pub mod server;
pub mod settings;
pub mod share;
pub mod share_cli;
pub mod shell_env;
pub mod specs;
pub mod sqlite_store;
pub mod state;
pub mod status;
pub mod sweep;
mod sweep_cli;
#[cfg(windows)]
pub mod sys;
#[cfg(unix)]
pub mod systemd;
mod tail_cli;
pub mod telemetry;
pub mod template_cli;
pub mod tls;
pub mod tls_cli;
pub mod transcript;
#[cfg(unix)]
pub mod upgrade;
pub mod usage;
pub mod util;
pub mod velocity;
mod velocity_cli;
pub mod velocity_perf;
mod verdict_cli;
pub mod vscode;
pub mod vt;
pub mod wait;
#[cfg(unix)]
mod wake;
pub mod watch;
mod watch_cli;
pub mod web;
pub mod workstate;
pub mod workstreams;

#[cfg(test)]
mod docs_drift;
#[cfg(test)]
mod test_golden;
#[cfg(test)]
#[path = "../tests/support/script.rs"]
mod test_support;

pub use hub::{CreateSession, Hub, HubError, HubEvent, HubOptions, RestoreOutcome, SessionView};
pub use server::{ServerOptions, router, serve};

pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
