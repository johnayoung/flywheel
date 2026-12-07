use crate::daemon::WorkerArgs;
use chrono::{DateTime, DurationRound, SecondsFormat, TimeDelta, Utc};
use flywheel_core::store::HarnessStore;
use flywheel_orchestrator::claims::ClaimStore;
use flywheel_orchestrator::orchestrate::{
    ScopeEnv, ScopeError, ScopePlan, ScopeRequest, ScopeVerdict, TaskScope, evaluate_scope,
    plan_scope,
};
use flywheel_orchestrator::policy::{
    DEFAULT_SESSION_PAUSE_CEILING_SECONDS, WorkPolicy, pause_account_of,
};
use flywheel_orchestrator::sources::DirectoryWorkSource;
use flywheel_orchestrator::store_registry::environ_from_process;
use flywheel_orchestrator::workflow::{default_store_registries, open_stores_for};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const SCOPE_SINCE_FLAG: &str = "--scope-since";

pub struct WorkerScope {
    pub plan: ScopePlan,
    pub scope: TaskScope,
    source: DirectoryWorkSource,
    control: Arc<dyn HarnessStore>,
    claims: Arc<dyn ClaimStore>,
    repo_root: PathBuf,
    true_base: String,
    pause_account: Option<String>,
}

impl std::fmt::Debug for WorkerScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerScope")
            .field("plan", &self.plan)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

fn scope_start() -> DateTime<Utc> {
    let now = Utc::now();
    now.duration_trunc(TimeDelta::milliseconds(1))
        .unwrap_or(now)
}

impl WorkerScope {
    pub fn open(
        args: &WorkerArgs,
        policy: Option<&WorkPolicy>,
        tasks_dir: &Path,
        db_path: &Path,
        repo_root: &Path,
    ) -> Result<Option<Self>, String> {
        if args.tasks.is_empty() {
            return Ok(None);
        }
        let since = match &args.scope_since {
            Some(raw) => DateTime::parse_from_rfc3339(raw)
                .map(|at| at.with_timezone(&Utc))
                .map_err(|e| format!("{SCOPE_SINCE_FLAG} {raw:?}: {e}"))?,
            None => scope_start(),
        };
        let stores = open_stores_for(
            policy,
            db_path,
            &default_store_registries(),
            &environ_from_process(),
        )
        .map_err(|e| format!("store error: {e}"))?;
        let source = DirectoryWorkSource::new(tasks_dir);
        let request = ScopeRequest {
            tasks: args.tasks.clone(),
            with_prerequisites: args.with_prereqs,
            worker_capabilities: policy
                .map(|p| p.execution_capabilities.clone())
                .unwrap_or_default(),
        };
        let true_base = policy
            .and_then(|p| p.submit_base.clone())
            .unwrap_or_else(|| "HEAD".to_owned());
        let env = ScopeEnv {
            repo_root: Some(repo_root),
            true_base: Some(&true_base),
            claims: Some(stores.claims.as_ref()),
            ..ScopeEnv::default()
        };
        let plan =
            plan_scope(&source, stores.core.as_ref(), &request, &env).map_err(|err| match err {
                ScopeError::UnmetPrerequisites(_) => format!(
                    "{err}. Run them first, or pass --with-prereqs to run them in this scope."
                ),
                other => other.to_string(),
            })?;
        let scope = plan.scope(since);
        let ceiling = policy.map_or(DEFAULT_SESSION_PAUSE_CEILING_SECONDS, |p| {
            p.worker_session_pause_ceiling_seconds
        });
        let pause_account = (ceiling > 0.0).then(|| pause_account_of(policy).to_owned());
        Ok(Some(Self {
            plan,
            scope,
            source,
            control: stores.core,
            claims: stores.claims,
            repo_root: repo_root.to_path_buf(),
            true_base,
            pause_account,
        }))
    }

    pub fn len(&self) -> usize {
        self.scope.len()
    }

    pub fn is_empty(&self) -> bool {
        self.scope.is_empty()
    }

    pub fn describe(&self) -> String {
        let mut line = format!("scoped to {}", self.plan.named.join(", "));
        if !self.plan.added.is_empty() {
            line.push_str(&format!(
                " (with prerequisites {})",
                self.plan.added.join(", ")
            ));
        }
        line
    }

    pub fn verdict(&self) -> Result<ScopeVerdict, ScopeError> {
        let env = ScopeEnv {
            repo_root: Some(&self.repo_root),
            true_base: Some(&self.true_base),
            claims: Some(self.claims.as_ref()),
            pause_account: self.pause_account.as_deref(),
            now: None,
        };
        evaluate_scope(
            &self.source,
            self.control.as_ref(),
            &self.plan,
            &self.scope,
            &env,
        )
    }

    pub fn member_flags(&self, args: &WorkerArgs) -> Vec<String> {
        let mut flags: Vec<String> = args.tasks.iter().map(|t| format!("--task={t}")).collect();
        if args.with_prereqs {
            flags.push("--with-prereqs".to_owned());
        }
        flags.push(format!(
            "{SCOPE_SINCE_FLAG}={}",
            self.scope
                .since()
                .to_rfc3339_opts(SecondsFormat::Millis, true)
        ));
        flags
    }
}

pub fn exit_code(loop_code: i32, verdict: &ScopeVerdict) -> i32 {
    if loop_code != 0 {
        loop_code
    } else if verdict.all_verified() {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flywheel_orchestrator::orchestrate::ScopeOutcome;

    #[test]
    fn exit_codes_follow_the_verdict_unless_the_loop_failed() {
        let verified = ScopeVerdict {
            outcomes: vec![("a".into(), ScopeOutcome::Verified)],
            prerequisites: Vec::new(),
        };
        let failed = ScopeVerdict {
            outcomes: vec![
                ("a".into(), ScopeOutcome::Verified),
                (
                    "b".into(),
                    ScopeOutcome::Failed {
                        reason: "grader unit failed".into(),
                    },
                ),
            ],
            prerequisites: Vec::new(),
        };
        assert_eq!(exit_code(0, &verified), 0);
        assert_eq!(exit_code(0, &failed), 1);
        assert_eq!(exit_code(2, &verified), 2);
        assert_eq!(
            failed.summary(),
            "scope: 1/2 verified -- a verified; b failed (grader unit failed)"
        );
        let with_prereqs = ScopeVerdict {
            outcomes: vec![("a".into(), ScopeOutcome::Verified)],
            prerequisites: vec![("p".into(), ScopeOutcome::Verified)],
        };
        assert_eq!(
            with_prereqs.summary(),
            "scope: 2/2 verified -- a verified; prerequisite p verified"
        );
        assert_eq!(exit_code(0, &with_prereqs), 0);
        let waiting = ScopeVerdict {
            outcomes: vec![(
                "a".into(),
                ScopeOutcome::Pending {
                    detail: String::new(),
                },
            )],
            prerequisites: vec![(
                "p".into(),
                ScopeOutcome::Pending {
                    detail: "running".into(),
                },
            )],
        };
        assert_eq!(
            waiting.waiting_line(),
            "scope: waiting -- a pending; prerequisite p pending (running)"
        );
    }

    #[test]
    fn the_scope_start_round_trips_through_the_member_flag() {
        let at = scope_start();
        let text = at.to_rfc3339_opts(SecondsFormat::Millis, true);
        let back = DateTime::parse_from_rfc3339(&text)
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(back, at);
    }
}
