//! Harness promotion (vision M8): whether an eval run is evidence enough to
//! make a candidate variant the project's harness, and the scoped
//! proposer's brief and answer.
//!
//! A promotion needs all of:
//! - the run's baseline carries the current harness (its rules and env,
//!   and its model when it pins one);
//! - the candidate differs from the baseline only in what a harness
//!   carries (model, rules, env), so the live worker can apply it;
//! - every graded trial of both ran a `test`-split task (unseen by the
//!   proposer, which reads `dev` only);
//! - on the run's primary metrics, none is `worse` and one is `better`
//!   (a tie is not evidence).

use std::collections::BTreeMap;
use std::path::Path;

use flywheel_orchestrator::harness::Setup;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::report::EvalReport;
use crate::set::{SetManifest, Split};
use crate::stats::{Metric, Verdict};
use crate::store::TrialRow;
use crate::variant::{ResolvedVariant, get_blob};

/// The proposer's brief. Frozen: its hash is written into every proposed
/// variant file.
pub const PROPOSER_MD: &str = include_str!("../proposer.md");
pub const OPEN: &str = "<!-- HARNESS_PROPOSAL -->";
pub const CLOSE: &str = "<!-- /HARNESS_PROPOSAL -->";

pub fn proposer_hash() -> String {
    hex::encode(Sha256::digest(PROPOSER_MD.as_bytes()))
}

/// The harness setup a variant carries: its model and rules. Its `[env]`
/// is the worker's environment (graders see it too), not a harness's.
pub fn setup_of(v: &ResolvedVariant, blobs: &Path) -> Result<Setup, String> {
    let rules = match &v.rules_blob {
        Some(blob) => Some(
            String::from_utf8(get_blob(blobs, blob).map_err(|e| e.to_string())?)
                .map_err(|_| format!("variant {}'s rules are not text", v.name))?,
        ),
        None => None,
    };
    Ok(Setup {
        model: v.model.clone(),
        rules,
        env: BTreeMap::new(),
    })
}

/// What differs between `a` and `b` beyond a harness's model and rules
/// (empty: a harness can carry the change).
pub fn non_harness_differences(a: &ResolvedVariant, b: &ResolvedVariant) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut differ = |same: bool, what: &'static str| {
        if !same {
            out.push(what);
        }
    };
    differ(a.agent == b.agent, "agent");
    differ(a.env == b.env, "env");
    differ(a.fw_sha256 == b.fw_sha256, "fw binary");
    differ(a.permission_mode == b.permission_mode, "permission_mode");
    differ(a.setting_sources == b.setting_sources, "setting_sources");
    differ(a.settings_blob == b.settings_blob, "settings");
    differ(a.repo == b.repo, "repo overlays");
    differ(a.claude_md_blob == b.claude_md_blob, "user CLAUDE.md");
    differ(a.skills == b.skills, "skills");
    differ(a.mcp_servers == b.mcp_servers, "mcp_servers");
    out
}

/// One comparison as evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub metric: String,
    pub primary: bool,
    pub verdict: String,
    pub delta: f64,
    pub ci_low: f64,
    pub ci_high: f64,
    pub mde: f64,
    pub tasks: usize,
}

/// The evidence a decision cites.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub run: String,
    pub set: String,
    pub set_hash: String,
    pub baseline: String,
    pub baseline_hash: String,
    pub variant: String,
    pub variant_hash: String,
    /// Tasks both ran (all `test` split for a promotion).
    pub tasks: Vec<String>,
    pub findings: Vec<Finding>,
}

/// The evidence of `candidate` against `baseline` in `report`.
pub fn evidence(
    report: &EvalReport,
    baseline: &str,
    candidate: &str,
    trials: &[TrialRow],
    variants: &BTreeMap<String, ResolvedVariant>,
) -> Result<Evidence, String> {
    let comparison = report
        .comparisons
        .iter()
        .find(|c| c.baseline == baseline && c.variant == candidate)
        .ok_or_else(|| {
            format!(
                "run {} compares no {candidate} against {baseline} (`fw eval report {} \
                 --baseline {baseline}`)",
                report.run_id, report.run_id
            )
        })?;
    let hash_of = |label: &str| -> Result<String, String> {
        variants
            .get(label)
            .map(|v| v.hash.clone())
            .ok_or_else(|| format!("run {} has no variant {label}", report.run_id))
    };
    let (bh, ch) = (hash_of(baseline)?, hash_of(candidate)?);
    let mut tasks: Vec<String> = trials
        .iter()
        .filter(|t| t.variant_hash == bh || t.variant_hash == ch)
        .filter(|t| t.oracle.is_some())
        .map(|t| t.task_id.clone())
        .collect();
    tasks.sort();
    tasks.dedup();
    let primary: Vec<Metric> = if comparison.primary.is_empty() {
        vec![Metric::Success, Metric::Cost]
    } else {
        comparison.primary.clone()
    };
    Ok(Evidence {
        run: report.run_id.clone(),
        set: report.set.clone(),
        set_hash: report.set_hash.clone(),
        baseline: baseline.to_owned(),
        baseline_hash: bh,
        variant: candidate.to_owned(),
        variant_hash: ch,
        tasks,
        findings: comparison
            .comparisons
            .iter()
            .map(|c| Finding {
                metric: c.metric.as_str().to_owned(),
                primary: primary.contains(&c.metric),
                verdict: c.verdict.as_str().to_owned(),
                delta: c.delta,
                ci_low: c.ci_low,
                ci_high: c.ci_high,
                mde: c.mde,
                tasks: c.tasks,
            })
            .collect(),
    })
}

/// Whether `evidence` promotes `candidate` over `baseline` while the
/// project runs `current` (`None`: the repo's own setup) with
/// `config_model` (the `model` setting) deciding the model when `current`
/// pins none: the setup to promote, or why not.
pub fn decide(
    evidence: &Evidence,
    baseline: &ResolvedVariant,
    candidate: &ResolvedVariant,
    blobs: &Path,
    current: Option<&Setup>,
    config_model: Option<&str>,
    set: &SetManifest,
) -> Result<Setup, String> {
    let base = setup_of(baseline, blobs)?;
    let live = current.cloned().unwrap_or_default();
    if base.rules != live.rules {
        return Err(format!(
            "the baseline {} is not the current harness (its rules differ): compare against \
             the setup workers run now",
            baseline.name
        ));
    }
    let live_model = live.model.clone().or(config_model.map(str::to_owned));
    if base.model != live_model {
        return Err(format!(
            "the baseline {} runs model {}, workers run {}: compare against the model workers \
             run now",
            baseline.name,
            base.model.as_deref().unwrap_or("(the agent's default)"),
            live_model.as_deref().unwrap_or("(the agent's default)")
        ));
    }
    let other = non_harness_differences(baseline, candidate);
    if !other.is_empty() {
        return Err(format!(
            "{} differs from {} in {}: a harness carries model, rules, and env only (commit \
             other changes to the repo instead)",
            candidate.name,
            baseline.name,
            other.join(", ")
        ));
    }
    let wanted = setup_of(candidate, blobs)?;
    if wanted == base {
        return Err(format!(
            "{} and {} carry the same harness",
            candidate.name, baseline.name
        ));
    }
    let seen: Vec<&String> = evidence
        .tasks
        .iter()
        .filter(|t| {
            set.tasks
                .iter()
                .find(|s| &s.id == *t)
                .is_none_or(|s| s.split != Split::Test)
        })
        .collect();
    if evidence.tasks.is_empty() {
        return Err(format!("run {} graded no trial of the two", evidence.run));
    }
    if !seen.is_empty() {
        return Err(format!(
            "run {} graded tasks outside the test split ({}): promote on unseen tasks only \
             (`fw eval replay SET --split test ...`)",
            evidence.run,
            seen.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let primary: Vec<&Finding> = evidence.findings.iter().filter(|f| f.primary).collect();
    if let Some(worse) = primary
        .iter()
        .find(|f| f.verdict == Verdict::Worse.as_str())
    {
        return Err(format!(
            "{} is worse on {} ({:+.1}, CI {:+.1} to {:+.1})",
            candidate.name, worse.metric, worse.delta, worse.ci_low, worse.ci_high
        ));
    }
    if !primary
        .iter()
        .any(|f| f.verdict == Verdict::Better.as_str())
    {
        return Err(format!(
            "{} is better on no primary metric ({}): a tie is not evidence",
            candidate.name,
            primary
                .iter()
                .map(|f| format!("{} {}", f.metric, f.verdict))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // A model the candidate shares with the baseline is what workers run
    // already: a harness that pinned one keeps it, else the `model`
    // setting keeps deciding. The harness's env carries over unchanged.
    Ok(Setup {
        model: if wanted.model != base.model {
            wanted.model
        } else {
            live.model
        },
        rules: wanted.rules,
        env: live.env,
    })
}

/// What the proposer may change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Rules,
    Model,
}

impl Scope {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "rules" => Ok(Self::Rules),
            "model" => Ok(Self::Model),
            other => Err(format!("--scope {other:?}: rules or model")),
        }
    }
}

/// The proposer's answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Proposal {
    pub rationale: String,
    #[serde(default)]
    pub rules: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// Parse the proposer's answer: one envelope, changing only `scope`.
pub fn parse_proposal(text: &str, scope: Scope) -> Result<Proposal, String> {
    let start = text
        .find(OPEN)
        .ok_or("the proposer's answer holds no proposal envelope")?;
    let body = &text[start + OPEN.len()..];
    let end = body
        .find(CLOSE)
        .ok_or("the proposal envelope is not closed")?;
    let proposal: Proposal = serde_json::from_str(body[..end].trim())
        .map_err(|e| format!("the proposal is not the JSON asked for: {e}"))?;
    if proposal.rationale.trim().is_empty() {
        return Err("the proposal gives no rationale".into());
    }
    match scope {
        Scope::Rules => {
            if proposal.model.is_some() {
                return Err("the proposal changes the model; its scope is rules".into());
            }
            let setup = Setup {
                rules: proposal.rules.clone(),
                ..Default::default()
            };
            if proposal.rules.is_none() {
                return Err("the proposal gives no rules".into());
            }
            setup.validate()?;
        }
        Scope::Model => {
            if proposal.rules.is_some() {
                return Err("the proposal changes the rules; its scope is the model".into());
            }
            let model = proposal.model.as_deref().unwrap_or("");
            if !["opus", "sonnet", "haiku"].contains(&model) {
                return Err(format!(
                    "the proposed model {model:?}: opus, sonnet, or haiku"
                ));
            }
        }
    }
    Ok(proposal)
}

/// The proposer's prompt: the brief, the scope, and where the staged
/// `dev` results are.
pub fn proposer_prompt(scope: Scope, current: &Setup, staged: &Path) -> String {
    format!(
        "{PROPOSER_MD}\n\n## This proposal\n\nScope: {}.\nThe current harness model: {}.\n\
         The current harness rules:\n\n{}\n\nThe dev-split results are staged under {} \
         (index.md first).\n",
        match scope {
            Scope::Rules => "rules (the full new rules text)",
            Scope::Model => "model (opus, sonnet, or haiku)",
        },
        current
            .model
            .as_deref()
            .unwrap_or("(the operator's default)"),
        current
            .rules
            .as_deref()
            .map_or_else(|| "(none)".to_owned(), |r| format!("```\n{r}\n```")),
        staged.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(metric: &str, primary: bool, verdict: Verdict) -> Finding {
        Finding {
            metric: metric.into(),
            primary,
            verdict: verdict.as_str().into(),
            delta: -12.0,
            ci_low: -20.0,
            ci_high: -4.0,
            mde: 8.0,
            tasks: 5,
        }
    }

    fn variant(name: &str, rules: Option<&str>, blobs: &Path) -> ResolvedVariant {
        let rules_blob = rules.map(|r| crate::variant::put_blob(blobs, r.as_bytes()).unwrap());
        ResolvedVariant {
            name: name.into(),
            agent: "claude-code".into(),
            model: Some("opus".into()),
            fw_path: "/bin/fw".into(),
            fw_sha256: "f".repeat(64),
            fw_version: "x".into(),
            agent_cli_version: String::new(),
            permission_mode: "bypassPermissions".into(),
            setting_sources: vec!["project".into(), "local".into()],
            env: BTreeMap::new(),
            settings_blob: None,
            repo: Vec::new(),
            claude_md_blob: None,
            skills: BTreeMap::new(),
            mcp_servers: BTreeMap::new(),
            unisolated: BTreeMap::new(),
            rules_blob,
            hash: format!("{name:0>64}"),
        }
    }

    fn set(split: Split) -> SetManifest {
        serde_json::from_value(serde_json::json!({
            "name": "s", "project_id": "p", "repo": "/r", "created_at": "2026-11-30T00:00:00Z",
            "tasks": [{"id": "t1", "source": "landed", "split": split, "tier": "uncalibrated",
                       "kind": "build", "base": "a", "reference": "b", "status": "validated"}]
        }))
        .unwrap()
    }

    fn ev(findings: Vec<Finding>) -> Evidence {
        Evidence {
            run: "r".into(),
            set: "s@v1".into(),
            set_hash: "h".into(),
            baseline: "base".into(),
            baseline_hash: "b".into(),
            variant: "cand".into(),
            variant_hash: "c".into(),
            tasks: vec!["t1".into()],
            findings,
        }
    }

    #[test]
    fn a_promotion_needs_unseen_tasks_a_live_baseline_and_a_better_primary() {
        let blobs = tempfile::tempdir().unwrap();
        let b = blobs.path();
        let base = variant("base", None, b);
        let cand = variant("cand", Some("Run targeted tests only."), b);
        let better = ev(vec![
            finding("success", true, Verdict::Tie),
            finding("cost", true, Verdict::Better),
        ]);
        let setup = decide(
            &better,
            &base,
            &cand,
            b,
            None,
            Some("opus"),
            &set(Split::Test),
        )
        .unwrap();
        assert_eq!(setup.rules.as_deref(), Some("Run targeted tests only."));
        assert_eq!(setup.model, None, "an unchanged model is not pinned");

        let err = decide(
            &better,
            &base,
            &cand,
            b,
            None,
            Some("opus"),
            &set(Split::Dev),
        )
        .unwrap_err();
        assert!(err.contains("outside the test split"), "{err}");
        let tie = ev(vec![
            finding("success", true, Verdict::Tie),
            finding("cost", true, Verdict::Tie),
            finding("turns", false, Verdict::Better),
        ]);
        let err = decide(&tie, &base, &cand, b, None, Some("opus"), &set(Split::Test)).unwrap_err();
        assert!(err.contains("a tie is not evidence"), "{err}");
        let worse = ev(vec![
            finding("success", true, Verdict::Worse),
            finding("cost", true, Verdict::Better),
        ]);
        let err = decide(
            &worse,
            &base,
            &cand,
            b,
            None,
            Some("opus"),
            &set(Split::Test),
        )
        .unwrap_err();
        assert!(err.contains("worse on success"), "{err}");
        // The baseline must be what workers run now.
        let live = Setup {
            rules: Some("old".into()),
            ..Default::default()
        };
        let err = decide(
            &better,
            &base,
            &cand,
            b,
            Some(&live),
            Some("opus"),
            &set(Split::Test),
        )
        .unwrap_err();
        assert!(err.contains("not the current harness"), "{err}");
        // The baseline's model must be the one workers run.
        let err = decide(
            &better,
            &base,
            &cand,
            b,
            None,
            Some("sonnet"),
            &set(Split::Test),
        )
        .unwrap_err();
        assert!(err.contains("workers run sonnet"), "{err}");
        // Only model and rules.
        let mut other = cand.clone();
        other.permission_mode = "plan".into();
        let err = decide(
            &better,
            &base,
            &other,
            b,
            None,
            Some("opus"),
            &set(Split::Test),
        )
        .unwrap_err();
        assert!(err.contains("permission_mode"), "{err}");
    }

    #[test]
    fn a_proposal_stays_in_its_scope() {
        let wrap = |json: &str| format!("thinking...\n{OPEN}\n{json}\n{CLOSE}\n");
        let ok = parse_proposal(
            &wrap(r#"{"rationale": "r", "rules": "Do X."}"#),
            Scope::Rules,
        )
        .unwrap();
        assert_eq!(ok.rules.as_deref(), Some("Do X."));
        assert!(
            parse_proposal(
                &wrap(r#"{"rationale": "r", "rules": "x", "model": "haiku"}"#),
                Scope::Rules
            )
            .is_err()
        );
        assert!(
            parse_proposal(&wrap(r#"{"rationale": "r", "model": "gpt"}"#), Scope::Model).is_err()
        );
        assert!(parse_proposal("no envelope", Scope::Rules).is_err());
    }
}
