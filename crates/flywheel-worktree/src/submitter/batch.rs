use super::*;
use crate::trailers::stamp_commit_messages_chained;
use std::collections::BTreeSet;

type StackLanded = (Vec<String>, Vec<GateGraderReceipt>);

pub const LANDING_BATCH_MAX: usize = 4;

struct StackMember {
    entry: QueueEntry,
    phase: String,
    worktree: PathBuf,
    branch: String,
    pre_tip: String,
    rebased: bool,
}

#[derive(Clone, Copy)]
pub(super) struct LandingFence<'a> {
    pub(super) queue: &'a LandingQueue,
    pub(super) ticket: &'a LandingTicket,
    pub(super) entry: &'a QueueEntry,
}

#[derive(Default)]
struct Stack {
    base: Option<(String, String)>,
    members: Vec<StackMember>,
    deferred: BTreeSet<String>,
}

impl GitWorktreeSubmitter {
    pub(super) fn check_fence(&self, fence: Option<&LandingFence<'_>>) -> Result<(), SubmitError> {
        let Some(LandingFence {
            queue,
            ticket,
            entry,
        }) = fence
        else {
            return Ok(());
        };
        if !queue.contains(entry)? {
            return Err(SubmitError::Fenced {
                reason: format!(
                    "{} (run {}) is no longer in the landing queue",
                    entry.task_id, entry.run_id
                ),
                dead: true,
            });
        }
        match ticket.entry_is_live(entry) {
            Ok(true) => Ok(()),
            Ok(false) => Err(SubmitError::Fenced {
                reason: format!(
                    "owner {} no longer holds the live lease {} (run {}) was queued under",
                    entry.owner, entry.task_id, entry.run_id
                ),
                dead: true,
            }),
            Err(err) => Err(SubmitError::Fenced {
                reason: format!("cannot read the claim of {} ({err})", entry.task_id),
                dead: false,
            }),
        }
    }

    pub(super) fn fenced_off(
        &self,
        queue: &LandingQueue,
        entry: &QueueEntry,
        reason: &str,
        dead: bool,
    ) -> Result<(), SubmitError> {
        if dead {
            self.log(format!(
                "landing queue: dropping {} (run {}) before landing: {reason}",
                entry.task_id, entry.run_id
            ));
            queue.drop_entry(entry)?;
        } else {
            self.log(format!(
                "landing queue: not landing {} (run {}): {reason}; leaving it queued",
                entry.task_id, entry.run_id
            ));
            if queue.contains(entry)? {
                queue.unmark(entry)?;
            }
        }
        Ok(())
    }

    pub(super) fn drain_queue(
        &self,
        queue: &LandingQueue,
        ticket: &LandingTicket,
    ) -> Result<(), SubmitError> {
        if let Err(err) = queue.prune_settlements(ticket.claims.as_ref(), (ticket.now)()) {
            self.log(format!(
                "landing queue: settlement prune failed ({err}); continuing"
            ));
        }
        let mut seen: BTreeSet<String> = BTreeSet::new();
        loop {
            let mut drained = Vec::new();
            for entry in queue.entries()? {
                if drained.len() == LANDING_BATCH_MAX {
                    break;
                }
                if !seen.insert(entry.run_id.clone()) {
                    continue;
                }
                if self.entry_is_landable_by_us(queue, ticket, &entry)? {
                    drained.push(entry);
                }
            }
            if drained.is_empty() {
                return Ok(());
            }
            self.land_batch(queue, ticket, drained)?;
        }
    }

    fn entry_is_landable_by_us(
        &self,
        queue: &LandingQueue,
        ticket: &LandingTicket,
        entry: &QueueEntry,
    ) -> Result<bool, SubmitError> {
        match ticket.entry_is_live(entry) {
            Ok(true) => Ok(true),
            Ok(false) => {
                self.log(format!(
                    "landing queue: dropping {} (run {}): owner {} no longer holds a live lease",
                    entry.task_id, entry.run_id, entry.owner
                ));
                queue.drop_entry(entry)?;
                Ok(false)
            }
            Err(err) => {
                self.log(format!(
                    "landing queue: cannot read the claim of {} ({err}); leaving it queued",
                    entry.task_id
                ));
                Ok(false)
            }
        }
    }

    fn land_batch(
        &self,
        queue: &LandingQueue,
        ticket: &LandingTicket,
        drained: Vec<QueueEntry>,
    ) -> Result<(), SubmitError> {
        if drained.len() == 1 || self.verify_command.is_none() {
            return self.land_one_at_a_time(queue, ticket, &drained, true);
        }
        let mut stack = Stack::default();
        let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.stack_and_verify(queue, ticket, &drained, &mut stack)
        }));
        let landed = match attempt {
            Ok(Ok(landed)) => landed,
            Ok(Err(err)) => {
                self.log(format!(
                    "landing batch: stacking failed ({}: {err}); landing its entries one at a time",
                    err.kind()
                ));
                None
            }
            Err(payload) => {
                self.log(format!(
                    "landing batch: stacking panicked ({}); landing its entries one at a time",
                    panic_message(payload.as_ref())
                ));
                None
            }
        };
        if let Some((stamped, receipts)) = landed {
            self.settle_batch(
                queue,
                std::mem::take(&mut stack.members),
                &stamped,
                &receipts,
            )?;
            let rest: Vec<QueueEntry> = drained
                .into_iter()
                .filter(|e| stack.deferred.contains(&e.run_id))
                .collect();
            return self.land_one_at_a_time(queue, ticket, &rest, false);
        }
        self.unstack(queue, &stack.members);
        self.land_one_at_a_time(queue, ticket, &drained, false)
    }

    fn land_one_at_a_time(
        &self,
        queue: &LandingQueue,
        ticket: &LandingTicket,
        entries: &[QueueEntry],
        fresh: bool,
    ) -> Result<(), SubmitError> {
        for entry in entries {
            if !fresh && !self.entry_is_landable_by_us(queue, ticket, entry)? {
                continue;
            }
            if let Some(outcome) = self.land_entry(queue, ticket, entry)? {
                self.log_settled(entry, &outcome);
            }
        }
        Ok(())
    }

    fn log_settled(&self, entry: &QueueEntry, outcome: &SubmitOutcome) {
        let verdict = match outcome {
            SubmitOutcome::Landed { .. } => "landed",
            SubmitOutcome::Parked { .. } => "parked",
            SubmitOutcome::NoOp { .. } => "no-op",
        };
        self.log(format!(
            "landing queue: settled {} (run {}, owner {}): {verdict}",
            entry.task_id, entry.run_id, entry.owner
        ));
    }

    fn stack_and_verify(
        &self,
        queue: &LandingQueue,
        ticket: &LandingTicket,
        drained: &[QueueEntry],
        stack: &mut Stack,
    ) -> Result<Option<StackLanded>, SubmitError> {
        for entry in drained {
            match self.stack_entry(entry, stack) {
                Ok(()) => {}
                Err(why) => {
                    self.log(format!(
                        "landing batch: deferring {} (run {}) to a one-at-a-time landing after \
                         the batch: {why}",
                        entry.task_id, entry.run_id
                    ));
                    stack.deferred.insert(entry.run_id.clone());
                }
            }
        }
        if stack.members.len() < 2 {
            self.log(format!(
                "landing batch: {} of {} entries stacked; landing one at a time",
                stack.members.len(),
                drained.len()
            ));
            return Ok(None);
        }
        let Some((base, base_sha)) = stack.base.clone() else {
            return Ok(None);
        };

        let id = fresh_batch_id();
        let size = u32::try_from(stack.members.len()).unwrap_or(u32::MAX);
        for (i, member) in stack.members.iter_mut().enumerate() {
            let batch = LandedBatch {
                id: id.clone(),
                index: u32::try_from(i + 1).unwrap_or(u32::MAX),
                size,
            };
            member.entry = queue.mark_verifying(&member.entry, batch)?;
        }

        let tip = stack.members.last().expect("two or more members");
        self.log(format!(
            "landing batch {id}: standing verify on the stacked tip of {size} entries ({})",
            stack
                .members
                .iter()
                .map(|m| m.entry.task_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        let verify = self.standing_verify(&tip.entry.request, &tip.worktree);
        if !verify.passed {
            self.log(format!(
                "landing batch {id}: the stacked tip failed the standing verify; landing its \
                 entries one at a time in queue order"
            ));
            return Ok(None);
        }

        let land_ref = self.materialize_landing_base(&tip.phase, &base)?;
        let land_sha = git_checked(&self.repo_root, &["rev-parse", &land_ref])?
            .trimmed()
            .to_owned();
        if land_sha != base_sha {
            self.log(format!(
                "landing batch {id}: {land_ref} moved during the batch ({base_sha} -> \
                 {land_sha}); landing its entries one at a time"
            ));
            return Ok(None);
        }
        for member in &stack.members {
            let fence = LandingFence {
                queue,
                ticket,
                entry: &member.entry,
            };
            if let Err(err) = self.check_fence(Some(&fence)) {
                self.log(format!(
                    "landing batch {id}: {err}; landing its entries one at a time"
                ));
                return Ok(None);
            }
        }

        let mut remap = BTreeMap::new();
        let mut link_base = base_sha.clone();
        let mut stamped = Vec::with_capacity(stack.members.len());
        for member in &stack.members {
            let req = &member.entry.request;
            let old_tip = git_checked(&member.worktree, &["rev-parse", "HEAD"])?
                .trimmed()
                .to_owned();
            let new_tip = stamp_commit_messages_chained(
                &self.repo_root,
                &link_base,
                &old_tip,
                &provenance_trailers(&req.task_id, &req.run_id, &member.phase),
                &mut remap,
            )?;
            link_base = old_tip;
            stamped.push(new_tip);
        }
        for (member, new_tip) in stack.members.iter().zip(&stamped) {
            git_checked(&member.worktree, &["reset", "--hard", new_tip])?;
        }
        let tip_branch = &stack.members.last().expect("two or more members").branch;
        if !self.ff_merge(tip_branch, &land_ref)? {
            self.log(format!(
                "landing batch {id}: cannot fast-forward {land_ref} to the stacked tip; landing \
                 its entries one at a time"
            ));
            return Ok(None);
        }
        self.log(format!(
            "landing batch {id}: merged {size} entries into {land_ref}"
        ));

        Ok(Some((stamped, verify.receipts)))
    }

    fn settle_batch(
        &self,
        queue: &LandingQueue,
        members: Vec<StackMember>,
        stamped: &[String],
        receipts: &[GateGraderReceipt],
    ) -> Result<(), SubmitError> {
        for (member, new_tip) in members.iter().zip(stamped) {
            let rung = if member.rebased {
                RUNG_REBASE
            } else {
                RUNG_FAST_FORWARD
            };
            self.record_landing(
                &member.entry.run_id,
                &Landed {
                    strategy: LANDING_STRATEGY_MERGE.to_owned(),
                    landed_ref: new_tip.clone(),
                    rung: rung.to_owned(),
                    agent_turns: None,
                    agent_wall_seconds: None,
                    batch: member.entry.batch.clone(),
                    receipts: receipts.to_vec(),
                },
            );
            if let Err(err) = self.teardown_on_done(&member.worktree, &member.branch) {
                self.log(format!(
                    "landing batch: {} landed but its worktree teardown failed: {err}",
                    member.entry.task_id
                ));
            }
            let outcome = SubmitOutcome::landed(LANDING_STRATEGY_MERGE, new_tip.clone());
            queue.settle(&member.entry, &outcome)?;
            self.log_settled(&member.entry, &outcome);
        }
        Ok(())
    }

    fn stack_entry(&self, entry: &QueueEntry, stack: &mut Stack) -> Result<(), String> {
        let req = &entry.request;
        let defer = |what: &str, err: &dyn fmt::Display| format!("{what}: {err}");
        let phase = self.phase_of(req.task_file.as_deref());
        let worktree = self.worktree(&req.task_id);
        let branch = self.branch(&req.task_id, &phase);
        let base = self
            .landing_base_for(&phase)
            .map_err(|e| defer("cannot resolve its landing base", &e))?;
        let base_sha = match &stack.base {
            Some((group_base, sha)) if *group_base == base => sha.clone(),
            Some((group_base, _)) => {
                return Err(format!(
                    "it lands onto {base}, not the batch's {group_base}"
                ));
            }
            None => git_checked(&self.repo_root, &["rev-parse", &base])
                .map_err(|e| defer("cannot read its landing base", &e))?
                .trimmed()
                .to_owned(),
        };
        let verdict = self
            .landability(req)
            .map_err(|e| defer("cannot read its worktree", &e))?;
        if !verdict.landable {
            return Err(verdict.reason);
        }
        let violations = self
            .protected_violations(&branch, &base)
            .map_err(|e| defer("cannot check protected paths", &e))?;
        if !violations.is_empty() {
            return Err(format!(
                "it touches protected path(s) {}",
                violations.join(", ")
            ));
        }

        let pre_tip = git_checked(&worktree, &["rev-parse", "HEAD"])
            .map_err(|e| defer("cannot read its branch tip", &e))?
            .trimmed()
            .to_owned();
        let stack_tip = match stack.members.last() {
            Some(prev) => git_checked(&prev.worktree, &["rev-parse", "HEAD"])
                .map_err(|e| defer("cannot read the stack tip", &e))?
                .trimmed()
                .to_owned(),
            None => base_sha.clone(),
        };
        let on_tip = self
            .is_ancestor(&stack_tip, &pre_tip)
            .map_err(|e| defer("cannot compare with the stack tip", &e))?;
        let rebased = !on_tip;
        if rebased {
            let rebase = git(&worktree, &["rebase", &stack_tip])
                .map_err(|e| defer("cannot rebase onto the stack", &e))?;
            if !rebase.ok() {
                let _ = git(&worktree, &["rebase", "--abort"]);
                self.restore_tip(&worktree, &pre_tip);
                return Err(format!(
                    "it does not rebase cleanly onto the stack ({stack_tip})"
                ));
            }
        }
        if rebased || !stack.members.is_empty() {
            match self.reverify(req, &worktree) {
                Ok(check) if check.passed => {}
                Ok(_) => {
                    self.restore_tip(&worktree, &pre_tip);
                    return Err("its command graders fail at its stacked position".to_owned());
                }
                Err(err) => {
                    self.restore_tip(&worktree, &pre_tip);
                    return Err(defer("its command graders could not run", &err));
                }
            }
        }
        if stack.base.is_none() {
            stack.base = Some((base, base_sha));
        }
        stack.members.push(StackMember {
            entry: entry.clone(),
            phase,
            worktree,
            branch,
            pre_tip,
            rebased,
        });
        Ok(())
    }

    fn unstack(&self, queue: &LandingQueue, members: &[StackMember]) {
        for member in members {
            self.restore_tip(&member.worktree, &member.pre_tip);
            if member.entry.is_verifying()
                && queue.contains(&member.entry).unwrap_or(false)
                && let Err(err) = queue.unmark(&member.entry)
            {
                self.log(format!(
                    "landing batch: cannot return {} to the queue's waiting state: {err}",
                    member.entry.task_id
                ));
            }
        }
    }

    fn restore_tip(&self, worktree: &Path, pre_tip: &str) {
        if let Err(err) = git_checked(worktree, &["reset", "--hard", pre_tip]) {
            self.log(format!(
                "landing batch: cannot restore {} to {pre_tip}: {err}",
                worktree.display()
            ));
        }
    }
}
