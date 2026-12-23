pub mod autopilot_supervisor;
pub mod cli;
pub mod config_verbs;
pub mod dashboard;
pub mod db_verbs;
pub mod docs;
pub mod eval_replay;
pub mod eval_verbs;
pub mod exec;
pub mod harness_verbs;
pub mod history_screen;
pub mod hub_audit;
pub mod hub_autopilot;
pub mod hub_eval;
pub mod hub_flywheel;
pub mod hub_graders;
pub mod hub_tasks;
pub mod ledger_verbs;
pub mod pricing;
pub mod project;
pub mod quit_prompt;
#[cfg(unix)]
pub mod self_update;
pub mod session;
pub mod session_screen;
pub mod slash;
pub mod snapshot;
pub mod spec;
pub mod tui;
pub mod worker_supervisor;

pub fn main_entry() -> i32 {
    pricing::install();
    let code = cli::run(std::env::args().collect());
    flywheel_agents::process_groups::terminate_all_blocking(
        flywheel_agents::hosts::DEFAULT_KILL_GRACE,
    );
    code
}
