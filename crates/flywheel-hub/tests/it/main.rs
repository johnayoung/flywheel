#![cfg(unix)]

#[path = "../support/mod.rs"]
mod support;

mod activity;
mod broadcast;
mod commands;
mod cross_machine;
mod digest;
mod endings;
mod event_log;
mod glyphs;
mod guarded_writes;
mod handoff;
mod labels;
mod launcher;
mod layout;
mod machines;
mod notify;
mod perms;
mod plugins;
mod pr;
mod queue;
mod record;
mod remote;
mod review;
mod scale;
mod search;
mod server;
mod settings;
mod share;
mod specs;
mod stalled_readers;
mod status;
mod sweep;
mod sweep_prune;
mod sweep_retention;
mod telemetry;
mod tls;
mod watches;
mod weak_link;
mod worktrees;
