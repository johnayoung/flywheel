//! The read-only reviewer of a ready draft: one row per draft version that
//! became ready, from the write of that draft to the reviewer's findings
//! (or the reason there is no review). The row is created in the same
//! transaction as the draft, so a newer draft supersedes every older
//! review in one write; every later step names where it comes from and
//! fails when the row moved on. Advice only: nothing here gates approval.

use super::{Draft, Res, SpecError, SpecStore, optional_text, params, required_text, too_long};
use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::Value;

/// The role a start noted for a draft review carries (`draftreview:<id>`).
pub const DRAFT_REVIEWER: &str = "draftreview";

/// The row exists: its reviewer is not linked yet (start not made, or its
/// request waits for the operator).
pub const STARTING: &str = "starting";
/// The reviewer session runs.
pub const REVIEWING: &str = "reviewing";
/// The reviewer reported.
pub const DONE: &str = "done";
/// No review: the start was refused, declined, or the reviewer vanished.
pub const NONE: &str = "none";
/// A newer draft came; this review is moot.
pub const SUPERSEDED: &str = "superseded";

/// The reviewer found nothing to say.
pub const NO_FINDINGS: &str = "no_findings";
/// The reviewer lists findings.
pub const FINDINGS: &str = "findings";

/// A check that passes on today's code, before any work exists.
pub const ALREADY_PASSES: &str = "already_passes";
/// A manual check that a command could do.
pub const COULD_BE_COMMAND: &str = "manual_could_be_command";
/// A command check that is not runnable as written.
pub const NOT_RUNNABLE: &str = "not_runnable";
/// A statement about the code that is wrong.
pub const WRONG_FACT: &str = "wrong_fact";

/// Findings one review may list.
pub const MAX_FINDINGS: usize = 30;
/// The longest finding text, evidence, or summary (characters).
const MAX_TEXT: usize = 2000;

/// The reason a finished review carries while its findings are with the
/// spec session for a revised draft.
pub const REVISING: &str = "revising";
/// How many drafts in a row the hub sends back to the spec session with
/// their review's findings; the next one's findings wait on the operator.
pub const REVISE_ROUNDS: i64 = 2;

/// One finding of a draft review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ReviewFinding {
    pub kind: String,
    pub criterion: Option<String>,
    pub text: String,
    pub evidence: Option<String>,
}

/// What a reviewer reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewReport {
    pub verdict: String,
    pub findings: Vec<ReviewFinding>,
    pub summary: Option<String>,
}

/// `spec_review`'s arguments, checked; errors name the field. `ids` are the
/// draft's criterion ids.
pub fn parse_report(args: &Value, draft: &Draft) -> Result<ReviewReport, String> {
    let verdict = required_text(args, "verdict", "verdict")?;
    if verdict != NO_FINDINGS && verdict != FINDINGS {
        return Err(format!(
            "verdict {verdict:?}: use {NO_FINDINGS:?} or {FINDINGS:?}"
        ));
    }
    let raw = args
        .get("findings")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if raw.len() > MAX_FINDINGS {
        return Err(format!(
            "findings has {} entries: at most {MAX_FINDINGS}",
            raw.len()
        ));
    }
    let mut findings = Vec::new();
    for (at, f) in raw.iter().enumerate() {
        let field = |name: &str| format!("findings[{at}].{name}");
        let kind = required_text(f, "kind", &field("kind"))?;
        if ![ALREADY_PASSES, COULD_BE_COMMAND, NOT_RUNNABLE, WRONG_FACT].contains(&kind.as_str()) {
            return Err(format!(
                "{}: {kind:?} is not {ALREADY_PASSES}, {COULD_BE_COMMAND}, {NOT_RUNNABLE}, or \
                 {WRONG_FACT}",
                field("kind")
            ));
        }
        let text = required_text(f, "text", &field("text"))?;
        too_long(&field("text"), &text, MAX_TEXT)?;
        let evidence = optional_text(f, "evidence", &field("evidence"))?;
        if let Some(e) = &evidence {
            too_long(&field("evidence"), e, MAX_TEXT)?;
        }
        let criterion = optional_text(f, "criterion", &field("criterion"))?;
        if let Some(c) = &criterion
            && !draft.criteria.iter().any(|k| &k.id == c)
        {
            return Err(format!(
                "{}: the draft has no criterion {c:?}",
                field("criterion")
            ));
        }
        findings.push(ReviewFinding {
            kind,
            criterion,
            text,
            evidence,
        });
    }
    match (verdict.as_str(), findings.is_empty()) {
        (NO_FINDINGS, false) => {
            return Err(format!(
                "verdict {NO_FINDINGS:?} with findings listed: use {FINDINGS:?}"
            ));
        }
        (FINDINGS, true) => {
            return Err(format!(
                "verdict {FINDINGS:?} with no finding listed: use {NO_FINDINGS:?}"
            ));
        }
        _ => {}
    }
    let summary = optional_text(args, "summary", "summary")?;
    if let Some(s) = &summary {
        too_long("summary", s, MAX_TEXT)?;
    }
    Ok(ReviewReport {
        verdict,
        findings,
        summary,
    })
}

/// One draft review.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DraftReview {
    pub spec_id: String,
    /// The draft version it reads.
    pub version: i64,
    pub state: String,
    #[serde(skip)]
    pub start_id: Option<String>,
    pub session_id: Option<String>,
    pub reason: Option<String>,
    pub verdict: Option<String>,
    pub findings: Vec<ReviewFinding>,
    pub summary: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl DraftReview {
    /// Whether the review is still being made.
    pub fn active(&self) -> bool {
        self.state == STARTING || self.state == REVIEWING
    }
}

const COLUMNS: &str = "spec_id, version, state, start_id, session_id, reason, verdict, \
                       findings_json, summary, created_at, updated_at";

fn review_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DraftReview> {
    Ok(DraftReview {
        spec_id: r.get(0)?,
        version: r.get(1)?,
        state: r.get(2)?,
        start_id: r.get(3)?,
        session_id: r.get(4)?,
        reason: r.get(5)?,
        verdict: r.get(6)?,
        findings: r
            .get::<_, Option<String>>(7)?
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default(),
        summary: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

/// The row of draft `version`, in the transaction that writes that draft.
pub(super) fn begin_in(
    tx: &rusqlite::Transaction<'_>,
    spec: &str,
    version: i64,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO spec_reviews (spec_id, version, state, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?4)",
        params![spec, version, STARTING, now],
    )
    .map(|_| ())
}

impl SpecStore {
    /// Spec `id`'s draft reviews, oldest draft first.
    pub fn draft_reviews(&self, id: &str) -> Res<Vec<DraftReview>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM spec_reviews WHERE spec_id = ?1 ORDER BY version"
            ))?
            .query_map(params![id], review_row)?
            .collect()
        })
    }

    /// Every review still being made, with whether a newer draft exists.
    pub fn live_draft_reviews(&self) -> Res<Vec<(DraftReview, bool)>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {COLUMNS}, version < (SELECT MAX(version) FROM spec_drafts d \
                 WHERE d.spec_id = spec_reviews.spec_id) FROM spec_reviews \
                 WHERE state IN (?1, ?2) ORDER BY spec_id, version"
            ))?
            .query_map(params![STARTING, REVIEWING], |r| {
                Ok((review_row(r)?, r.get::<_, bool>(11)?))
            })?
            .collect()
        })
    }

    /// The review whose pending start is `start`.
    pub fn review_of_start(&self, start: &str) -> Res<Option<DraftReview>> {
        self.review_where("start_id = ?1", start)
    }

    /// The review `session` was started for.
    pub fn review_of_session(&self, session: &str) -> Res<Option<DraftReview>> {
        self.review_where("session_id = ?1", session)
    }

    fn review_where(&self, filter: &str, value: &str) -> Res<Option<DraftReview>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {COLUMNS} FROM spec_reviews WHERE {filter}"),
                params![value],
                review_row,
            )
            .optional()
        })
    }

    /// Note the pending start `start` as the one that makes the reviewer
    /// of draft `version`, while that row is the newest, starting, and
    /// has no start yet: whether it took (one start per review).
    pub fn claim_review(&self, id: &str, version: i64, start: &str, now: i64) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_reviews SET start_id = ?3, reason = NULL, updated_at = ?4 \
                 WHERE spec_id = ?1 AND version = ?2 AND state = ?5 AND start_id IS NULL \
                 AND version = (SELECT MAX(version) FROM spec_drafts WHERE spec_id = ?1)",
                params![id, version, start, now, STARTING],
            )
            .map(|n| n > 0)
        })
    }

    /// Say what the start of a claimed review waits on.
    pub fn note_review(&self, id: &str, version: i64, start: &str, reason: &str) -> Res<()> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_reviews SET reason = ?4 WHERE spec_id = ?1 AND version = ?2 \
                 AND state = ?5 AND start_id = ?3",
                params![id, version, start, reason, STARTING],
            )
            .map(|_| ())
        })
    }

    /// Make `session` the reviewer of the review whose start is `start`,
    /// in one write that holds only while the row is still starting that
    /// start and is the newest draft's: the row it linked.
    pub fn link_review(&self, start: &str, session: &str, now: i64) -> Res<Option<DraftReview>> {
        self.transaction(|tx| {
            let changed = tx.execute(
                "UPDATE spec_reviews SET state = ?3, session_id = ?2, start_id = NULL, \
                 reason = NULL, updated_at = ?4 WHERE start_id = ?1 AND state = ?5 \
                 AND version = (SELECT MAX(version) FROM spec_drafts d \
                                WHERE d.spec_id = spec_reviews.spec_id)",
                params![start, session, REVIEWING, now, STARTING],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            tx.query_row(
                &format!("SELECT {COLUMNS} FROM spec_reviews WHERE session_id = ?1"),
                params![session],
                review_row,
            )
            .optional()
        })
    }

    /// End review `version` of `id` as no review, with `reason`: only from
    /// an active state and, when given, only while `start` or `session` is
    /// still the row's. Whether it moved.
    pub fn end_review(
        &self,
        id: &str,
        version: i64,
        (start, session): (Option<&str>, Option<&str>),
        reason: &str,
        now: i64,
    ) -> Res<bool> {
        self.settle_review(id, version, NONE, (start, session), reason, now)
    }

    /// Mark review `version` of `id` superseded, while a newer draft
    /// exists and the row is still active.
    pub fn supersede_review(&self, id: &str, version: i64, now: i64) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_reviews SET state = ?3, start_id = NULL, updated_at = ?4 \
                 WHERE spec_id = ?1 AND version = ?2 AND state IN (?5, ?6) \
                 AND version < (SELECT MAX(version) FROM spec_drafts WHERE spec_id = ?1)",
                params![id, version, SUPERSEDED, now, STARTING, REVIEWING],
            )
            .map(|n| n > 0)
        })
    }

    fn settle_review(
        &self,
        id: &str,
        version: i64,
        state: &str,
        (start, session): (Option<&str>, Option<&str>),
        reason: &str,
        now: i64,
    ) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_reviews SET state = ?3, reason = ?4, start_id = NULL, \
                 updated_at = ?5 WHERE spec_id = ?1 AND version = ?2 AND state IN (?6, ?7) \
                 AND (?8 IS NULL OR start_id = ?8) AND (?9 IS NULL OR session_id = ?9)",
                params![
                    id, version, state, reason, now, STARTING, REVIEWING, start, session
                ],
            )
            .map(|n| n > 0)
        })
    }

    /// Keep what `session` reported, in one write that holds only while
    /// its review is running and its draft is still the newest: the
    /// review, or why not.
    pub fn finish_review(
        &self,
        session: &str,
        report: &ReviewReport,
        revise: bool,
        now: i64,
    ) -> Res<Result<DraftReview, String>> {
        let findings = serde_json::to_string(&report.findings)
            .map_err(|e| SpecError::Invalid(e.to_string()))?;
        self.transaction(|tx| {
            let Some(row) = tx
                .query_row(
                    &format!("SELECT {COLUMNS} FROM spec_reviews WHERE session_id = ?1"),
                    params![session],
                    review_row,
                )
                .optional()?
            else {
                return Ok(Err(
                    "this session is not the draft reviewer the hub started for a spec".to_owned(),
                ));
            };
            if row.state == DONE {
                return Ok(Err(
                    "this review is recorded already: it reports once".to_owned()
                ));
            }
            let latest: Option<i64> = tx.query_row(
                "SELECT MAX(version) FROM spec_drafts WHERE spec_id = ?1",
                params![row.spec_id],
                |r| r.get(0),
            )?;
            if latest != Some(row.version) {
                return Ok(Err(format!(
                    "a newer draft than v{} arrived: this review is superseded; end your turn",
                    row.version
                )));
            }
            if row.state != REVIEWING {
                return Ok(Err(format!(
                    "this review ended already ({}): end your turn",
                    row.reason.as_deref().unwrap_or(&row.state)
                )));
            }
            // With findings on a draft still waiting on Approve, the spec
            // goes back to its session in this same write (so an Approve
            // meets one state or the other), unless the last
            // `REVISE_ROUNDS` drafts went back already.
            let ready = super::read_spec(tx, &row.spec_id)?
                .is_some_and(|s| s.state == super::SpecState::Ready);
            let sent_back: i64 = tx.query_row(
                "SELECT count(*) FROM spec_reviews WHERE spec_id = ?1 AND version < ?2 \
                 AND version >= ?2 - ?3 AND state = ?4 AND reason = ?5",
                params![row.spec_id, row.version, REVISE_ROUNDS, DONE, REVISING],
                |r| r.get(0),
            )?;
            let revising =
                revise && ready && !report.findings.is_empty() && sent_back < REVISE_ROUNDS;
            let reason = revising.then_some(REVISING);
            tx.execute(
                "UPDATE spec_reviews SET state = ?3, verdict = ?4, findings_json = ?5, \
                 summary = ?6, reason = ?8, updated_at = ?7 \
                 WHERE spec_id = ?1 AND version = ?2",
                params![
                    row.spec_id,
                    row.version,
                    DONE,
                    report.verdict,
                    findings,
                    report.summary,
                    now,
                    reason
                ],
            )?;
            if revising {
                super::set_state(tx, &row.spec_id, super::SpecState::Writing)?;
            }
            Ok(Ok(DraftReview {
                state: DONE.to_owned(),
                verdict: Some(report.verdict.clone()),
                findings: report.findings.clone(),
                summary: report.summary.clone(),
                reason: reason.map(str::to_owned),
                updated_at: now,
                ..row
            }))
        })
    }
}

impl SpecStore {
    /// The findings of draft `version` could not be handed to the spec
    /// session: the draft waits on the operator again, findings beside it.
    pub fn revise_undelivered(&self, spec: &str, version: i64) -> Res<()> {
        self.transaction(|tx| {
            let marked = tx.execute(
                "UPDATE spec_reviews SET reason = NULL \
                 WHERE spec_id = ?1 AND version = ?2 AND state = ?3 AND reason = ?4",
                params![spec, version, DONE, REVISING],
            )?;
            let latest: Option<i64> = tx.query_row(
                "SELECT MAX(version) FROM spec_drafts WHERE spec_id = ?1",
                params![spec],
                |r| r.get(0),
            )?;
            let writing =
                super::read_spec(tx, spec)?.is_some_and(|s| s.state == super::SpecState::Writing);
            if marked > 0 && writing && latest == Some(version) {
                super::set_state(tx, spec, super::SpecState::Ready)?;
            }
            Ok(())
        })
    }
}

/// Whether draft `version` of `spec` is with its session for a revised
/// draft after its review.
pub(super) fn revising_in(
    conn: &rusqlite::Connection,
    spec: &str,
    version: i64,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*) FROM spec_reviews \
         WHERE spec_id = ?1 AND version = ?2 AND state = ?3 AND reason = ?4",
        params![spec, version, DONE, REVISING],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// Why a draft with its session for a revision is not approved.
pub(super) fn revising_refusal(spec: &str, version: i64) -> String {
    format!(
        "spec {spec} is being revised: its session is answering the review of draft v{version} \
         in a new draft; approve that one when it is written"
    )
}

/// What the spec session is told when its draft's review found something:
/// answer every finding in one revised draft.
pub fn revise_prompt(name: &str, review: &DraftReview) -> String {
    use std::fmt::Write as _;
    let mut out = format!(
        "From the flywheel hub: the read-only reviewer of draft v{} of spec {name} checked it \
         against the code and found {}. The operator has not been asked to approve this draft. \
         Record one revised draft with spec_draft that answers every finding: fix a wrong fact \
         after reading the code yourself; replace a check that already passes with one that \
         fails until the work is done, or say in its criterion that it is a guard that must stay \
         green; turn a manual check into a command where the finding shows one. A command check \
         is one shell command line, with no words of explanation and no placeholders. Where a \
         finding is wrong, keep the draft and say why in a decision. Do not ask the operator \
         unless a finding changes what they asked for (then spec_ask). The revised draft gets \
         its own review.\n",
        review.version,
        if review.findings.len() == 1 {
            "1 thing".to_owned()
        } else {
            format!("{} things", review.findings.len())
        }
    );
    for (i, f) in review.findings.iter().enumerate() {
        let _ = write!(out, "\n{}. [{}]", i + 1, f.kind);
        if let Some(c) = f.criterion.as_deref() {
            let _ = write!(out, " {c}:");
        }
        let _ = write!(out, " {}", f.text);
        if let Some(e) = f.evidence.as_deref() {
            let _ = write!(out, "\n   evidence: {e}");
        }
    }
    out.push('\n');
    out
}

/// What a draft reviewer is first told: read-only, the draft as the export
/// will read it, and what to report with `spec_review`.
pub fn prompt(name: &str, version: i64, folder: &std::path::Path, markdown: &str) -> String {
    format!(
        "You are the read-only reviewer of draft v{version} of spec {name} for the code in \
         {folder}. You are in a fresh worktree of it at its current commit. Do not edit any file \
         of the repository, do not commit, push, or land, and never change the draft: you only \
         report. The operator reads your report beside the draft before approving; it never \
         blocks them.\n\n\
         Read the draft below against the code, then:\n\
         1. Run each command check of a criterion here, on today's code, exactly as written. A \
         check that fails because the work does not exist yet is as it should be. Report one \
         that is not runnable as written: it contains prose, a <placeholder>, or text after the \
         command that is not shell (kind not_runnable, with the output as evidence; the hub only \
         refuses what does not parse, so prose that parses reaches you). Report one that already \
         passes (kind already_passes: it proves nothing before any work, unless the criterion \
         declares it a guard), or that matches no test (it cannot fail), and one whose result \
         today contradicts its criterion (kind wrong_fact, with the output as evidence).\n\
         2. For each manual check, say whether a command could do it (kind \
         manual_could_be_command; put the command in the evidence).\n\
         3. Check every statement the draft makes about the code (paths, names, behavior, what \
         exists or not) against the code; report each that is wrong (kind wrong_fact, with \
         file:line as evidence).\n\n\
         Report once with mcp__flywheel__spec_review {{verdict, findings, summary?}}: verdict \
         \"findings\" with each finding {{kind, criterion?, text, evidence?}}, or verdict \
         \"no_findings\" with none. Then end your turn.\n\n\
         The draft:\n\n{markdown}",
        folder = folder.display()
    )
}
