//! The flywheel-hub integration tests, one binary: each module is a former
//! `tests/<name>.rs` file. Shared helpers are wired once here.
//!
//! Unix-only: sessions run `sh` scripts and the tests read modes and send
//! signals. The Windows hub is checked by running it (docs/hub.md).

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
mod telemetry;
mod tls;
mod watches;
mod weak_link;
mod worktrees;
