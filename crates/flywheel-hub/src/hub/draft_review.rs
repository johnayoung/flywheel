//! The reader of a ready draft: one fresh read-only reviewer per draft
//! version, started under the agent-starts policy, limits, and quota on the
//! review role's model, reporting once with `spec_review`. Advice only: it
//! never edits the draft and never blocks Approve. A review that cannot
//! start reads "no review" on the spec; a newer draft supersedes it.
//!
//! Every multi-step part (the claim of a review's start, the start, the
//! link, the clean-up of a superseded review) runs under the build lock,
//! as a build's starts do, and each step names the row state it comes
//! from: the periodic tick and the operator's actions (Approve, Withdraw,
//! Reopen, approving or declining the start) meet it whole or not at all.
//! A report and a newer draft are single store writes that decide against
//! each other.

use super::spec_build::QUIET_MS;
use super::specs::{BUILD_LOCK, spec_err};
use super::starts::{Opened, running_agent};
use super::{Hub, HubError, SessionView};
use crate::agent::SessionKind;
use crate::config::SpecRole;
use crate::specs::review::{self, DRAFT_REVIEWER, DraftReview};
use crate::state::{PendingStart, StateError, WorktreeRequest, new_id, validate_name};
use crate::telemetry::now_ms;
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

impl Hub {
    /// `spec_review` from agent session `session`: only the session the
    /// hub started as a draft's reviewer, once, while its draft is the
    /// newest.
    pub(crate) fn agent_spec_review(
        &self,
        session: &str,
        args: &Value,
    ) -> Result<String, HubError> {
        let Some(row) = self.specs.review_of_session(session).map_err(spec_err)? else {
            return Err(StateError::Invalid(
                "this session is not the draft reviewer the hub started for a spec: only that \
                 session reports for it"
                    .into(),
            )
            .into());
        };
        let record = self.specs.get(&row.spec_id).map_err(spec_err)?;
        let Some(stored) = record.draft.as_ref() else {
            return Err(StateError::Invalid("the spec has no draft".into()).into());
        };
        if stored.version != row.version {
            return Err(StateError::Conflict(format!(
                "a newer draft than v{} arrived: this review is superseded; end your turn",
                row.version
            ))
            .into());
        }
        let report = review::parse_report(args, &stored.body).map_err(StateError::Invalid)?;
        // Findings go back to the spec's session for one revised draft,
        // when it has one that runs to take them.
        let author = record.spec.session_id.as_deref().filter(|sid| {
            self.store()
                .sessions()
                .iter()
                .any(|s| s.id == *sid && running_agent(s))
        });
        let done = self
            .specs
            .finish_review(session, &report, author.is_some(), now_ms())
            .map_err(spec_err)?
            .map_err(StateError::Conflict)?;
        let revising = done.reason.as_deref() == Some(review::REVISING);
        if revising {
            let sent =
                self.to_spec_session(author, &review::revise_prompt(&record.spec.name, &done));
            if sent["delivered"] == Value::Bool(false) {
                let _ = self.specs.revise_undelivered(&done.spec_id, done.version);
            }
        }
        self.spec_changed(
            &done.spec_id,
            "spec.reviewed",
            Some(session),
            json!({ "spec": done.spec_id, "version": done.version, "verdict": report.verdict,
                    "findings": report.findings.len() }),
        );
        Ok("Recorded: the operator reads it beside the draft. End your turn.".into())
    }

    /// What a new session for `record` is told, with the review findings
    /// its last session was sent and had not yet answered.
    pub(super) fn resume_prompt_with_review(&self, record: &crate::specs::SpecRecord) -> String {
        let mut out = crate::specs::resume_prompt(record);
        let latest = record.draft.as_ref().map(|d| d.version);
        let owed = self
            .specs
            .draft_reviews(&record.spec.id)
            .unwrap_or_default()
            .into_iter()
            .find(|r| Some(r.version) == latest && r.reason.as_deref() == Some(review::REVISING));
        if let Some(r) = owed {
            out.push_str("\n\n");
            out.push_str(&review::revise_prompt(&record.spec.name, &r));
        }
        out
    }

    /// A draft was written for `spec`: start what its reviews need.
    pub(super) fn draft_reviews_begin(self: &Arc<Self>, spec: &str) {
        self.draft_reviews_drive(spec, now_ms());
    }

    /// The tick's look at every review still being made.
    pub(super) fn draft_reviews_tick(self: &Arc<Self>, now: i64) {
        let Ok(live) = self.specs.live_draft_reviews() else {
            return;
        };
        let specs: BTreeSet<String> = live.into_iter().map(|(r, _)| r.spec_id).collect();
        for spec in specs {
            self.draft_reviews_drive(&spec, now);
        }
    }

    /// Take every active review of `spec` one step, under the build lock.
    fn draft_reviews_drive(self: &Arc<Self>, spec: &str, now: i64) {
        let _one = BUILD_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        if self.stopping() {
            return;
        }
        let Ok(live) = self.specs.live_draft_reviews() else {
            return;
        };
        for (row, stale) in live.into_iter().filter(|(r, _)| r.spec_id == spec) {
            self.draft_review_step(&row, stale, now);
        }
    }

    fn draft_review_step(self: &Arc<Self>, row: &DraftReview, stale: bool, now: i64) {
        let (id, version) = (row.spec_id.as_str(), row.version);
        if stale {
            // A newer draft: its request is taken back and its session
            // hung up (both idempotent), then the row reads superseded.
            if let Some(start) = row.start_id.as_deref() {
                self.drop_start_key(start);
            }
            if let Some(sid) = row.session_id.as_deref() {
                self.stop_session(sid);
            }
            if matches!(self.specs.supersede_review(id, version, now), Ok(true)) {
                self.spec_changed(
                    id,
                    "spec.reviewed",
                    None,
                    json!({ "spec": id, "version": version, "superseded": true }),
                );
            }
            return;
        }
        match (
            row.state.as_str(),
            row.start_id.as_deref(),
            row.session_id.as_deref(),
        ) {
            (review::STARTING, None, _) => self.draft_review_start(row, now),
            (review::STARTING, Some(start), _) => {
                // The lock is held by every start in flight: a request
                // that is not there now is gone for good.
                if !self.start_held(start) {
                    self.end_draft_review(
                        row,
                        (Some(start), None),
                        "the reviewer's start request is gone (the session that held it was \
                         removed)",
                    );
                }
            }
            (review::REVIEWING, _, Some(sid)) => {
                if let Some(gone) = self.session_gone(sid) {
                    self.end_draft_review(
                        row,
                        (None, Some(sid)),
                        &format!("the reviewer's {gone} before it reported"),
                    );
                } else if self.quiet_for(sid, row.updated_at, now) >= QUIET_MS {
                    self.end_draft_review(
                        row,
                        (None, Some(sid)),
                        &format!(
                            "the reviewer was quiet for {} minutes without reporting",
                            QUIET_MS / 60_000
                        ),
                    );
                }
            }
            _ => {}
        }
    }

    /// `row` is no review, with `reason`.
    fn end_draft_review(
        &self,
        row: &DraftReview,
        held: (Option<&str>, Option<&str>),
        reason: &str,
    ) {
        let ended = self
            .specs
            .end_review(&row.spec_id, row.version, held, reason, now_ms());
        if matches!(ended, Ok(true)) {
            self.spec_changed(
                &row.spec_id,
                "spec.reviewed",
                None,
                json!({ "spec": row.spec_id, "version": row.version, "none": reason }),
            );
        }
    }

    /// Start the reviewer of `row` (not yet claimed), under the build lock.
    fn draft_review_start(self: &Arc<Self>, row: &DraftReview, now: i64) {
        if self.stopping() {
            return;
        }
        let Ok(record) = self.specs.get(&row.spec_id) else {
            return;
        };
        let no_start = (None, None);
        if record.spec.state.is_locked() {
            return self.end_draft_review(
                row,
                no_start,
                &format!(
                    "the spec was {} before its review started",
                    record.spec.state.as_str()
                ),
            );
        }
        let Some(draft) = record.draft.as_ref().filter(|d| d.version == row.version) else {
            return;
        };
        let said = |why: &dyn std::fmt::Display| format!("the reviewer could not start: {why}");
        let (workspace_id, folder) = match self.spec_workspace(&record.spec.folder) {
            Ok(found) => found,
            Err(why) => return self.end_draft_review(row, no_start, &said(&why)),
        };
        let name = match validate_name(&format!("draft-review-{}", record.spec.name)) {
            Ok(name) => name,
            Err(why) => return self.end_draft_review(row, no_start, &said(&why)),
        };
        let markdown = crate::specs::render_markdown(&record.spec, draft, now);
        let pending = PendingStart {
            id: new_id(),
            workspace_id,
            name: Some(self.unique_session_name(&name)),
            kind: SessionKind::Claude,
            prompt: Some(review::prompt(
                &record.spec.name,
                row.version,
                &folder,
                &markdown,
            )),
            folder: Some(folder),
            // A worktree at the folder's commit: the reviewer runs the
            // checks there, never in the operator's checkout.
            worktree: Some(WorktreeRequest {
                task: format!("draft-review-v{}-{}", row.version, &new_id()[..4]),
                base: None,
            }),
            in_worktree: None,
            launch: None,
            account: None,
            created_at: Utc::now(),
            labels: Default::default(),
            build_budget: None,
            top_level: false,
            reviewing: None,
            spec: false,
        };
        let key = format!("{DRAFT_REVIEWER}:{}", pending.id);
        // In flight from before the claim to the link.
        let _flying = self.start_flying(&pending.id);
        // One start per review: another step took it, or a newer draft
        // came, and then this is not ours to start.
        if !matches!(
            self.specs
                .claim_review(&row.spec_id, row.version, &key, now_ms()),
            Ok(true)
        ) {
            return;
        }
        match self.start_under_spec(&record.spec, SpecRole::Review, pending) {
            Ok(Opened::Started(_)) => {}
            Ok(Opened::Waiting { request, .. }) => {
                let _ = self.specs.note_review(
                    &row.spec_id,
                    row.version,
                    &key,
                    &format!(
                        "waiting for you to allow the reviewer's start (request {})",
                        request.id
                    ),
                );
                self.spec_changed(
                    &row.spec_id,
                    "spec.reviewed",
                    None,
                    json!({ "spec": row.spec_id, "version": row.version, "waiting": request.id }),
                );
            }
            Err(why) => self.end_draft_review(row, (Some(&key), None), &said(&why)),
        }
    }

    /// A reviewer start the hub made (or the operator allowed) linked a
    /// session: the review it was for reads reviewing, or, when that moved
    /// on (a newer draft, no review), the session is hung up.
    pub(super) fn draft_review_linked(&self, pending: &PendingStart, view: &SessionView) {
        let key = format!("{DRAFT_REVIEWER}:{}", pending.id);
        if !matches!(self.specs.review_of_start(&key), Ok(Some(_))) {
            return;
        }
        match self.specs.link_review(&key, &view.record.id, now_ms()) {
            Ok(Some(row)) => self.spec_changed(
                &row.spec_id,
                "spec.reviewed",
                Some(&view.record.id),
                json!({ "spec": row.spec_id, "version": row.version, "session": view.record.id }),
            ),
            _ => self.stop_session(&view.record.id),
        }
    }

    /// The operator declined a reviewer start: no review.
    pub(super) fn draft_review_declined(&self, removed: &PendingStart) {
        let key = format!("{DRAFT_REVIEWER}:{}", removed.id);
        if let Ok(Some(row)) = self.specs.review_of_start(&key) {
            self.end_draft_review(
                &row,
                (Some(&key), None),
                "you declined the reviewer's start",
            );
        }
    }

    /// Whether pending start `id` is a draft review's.
    pub(super) fn is_draft_review_start(&self, id: &str) -> bool {
        matches!(
            self.specs
                .review_of_start(&format!("{DRAFT_REVIEWER}:{id}")),
            Ok(Some(_))
        )
    }

    /// The draft reviews of a spec as its view lists them: each with the
    /// session it runs in, and whether a newer draft superseded it.
    pub(super) fn draft_reviews_view(&self, id: &str, latest: Option<i64>) -> Vec<Value> {
        self.specs
            .draft_reviews(id)
            .unwrap_or_default()
            .iter()
            .map(|r| {
                let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
                v["superseded"] =
                    (r.state == review::SUPERSEDED || latest.is_some_and(|l| r.version < l)).into();
                v["session"] = r
                    .session_id
                    .as_deref()
                    .map_or(Value::Null, |sid| self.session_ref(sid));
                v
            })
            .collect()
    }
}
