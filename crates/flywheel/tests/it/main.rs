#![cfg(unix)]

#[path = "../../../flywheel-core/tests/support/pg_container.rs"]
mod pg_container;
#[path = "../../../flywheel-hub/tests/support/script.rs"]
mod script;
#[path = "../support/mod.rs"]
mod support;

mod account_pauses_in_loop;
mod audit_record;
mod closed_stdout;
mod codex_commit_paths;
mod config_trust;
mod eval_cli;
mod eval_trial;
mod exec_cli;
mod gate_decision_cli;
mod harness_cli;
mod help_dump;
mod home_project;
mod hub_attach;
mod hub_audit;
mod hub_autopilot;
mod hub_fanout;
mod hub_flywheel;
mod hub_handoff;
mod hub_lifecycle;
mod hub_login_rolling;
mod hub_promote;
mod hub_queue;
mod hub_record_handoff;
mod hub_slowloris;
mod hub_status;
mod land_cli;
mod nested_locks;
mod pauses_verb;
mod reland_cli;
mod reland_in_loop;
mod self_update_drain;
mod self_update_hub;
mod self_update_install;
mod self_update_stores;
mod spec_approve_real_provider;
mod stop_reason_in_loop;
mod store_partition;
mod unattended_agents;
mod worker_account;
mod worker_scope;
mod worker_shutdown;
