use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use flywheel_core::harness::DEFAULT_AGENT_ID;
use flywheel_core::lifecycle::estimate_mark;
use flywheel_eval::promote::{self, Evidence, Scope};
use flywheel_eval::report::{EvalReport, Filter};
use flywheel_eval::set::{SetDir, SetManifest, Split};
use flywheel_eval::store::{EvalStore, TrialRow};
use flywheel_eval::variant::ResolvedVariant;
use flywheel_orchestrator::harness::{self, EventKind, Manifest};

use crate::eval_verbs::Ctx;

pub const HARNESS_VERB: &str = "harness";

#[derive(Debug, Parser)]
#[command(
    name = "fw harness",
    about = "The agent harness workers run: versions promoted on eval evidence, with fallback",
    after_help = "Docs: fw docs eval"
)]
struct HarnessCli {
    #[command(subcommand)]
    command: HarnessCommand,
}

#[derive(Debug, Subcommand)]
enum HarnessCommand {
    /// The version workers run now, and every version.
    Show(ViewArgs),
    /// Every decision, oldest first: promoted, rejected, rolled back, fell
    /// back.
    Log(ViewArgs),
    /// Propose a candidate variant from RUN's dev-split results: a reader
    /// agent that sees only those, writes nothing, and answers with new
    /// rules (or a model); flywheel writes evals/variants/NAME.toml.
    Propose(ProposeArgs),
    /// Make VARIANT the harness on RUN's evidence: test-split tasks only,
    /// against the current harness, better on a primary metric and worse
    /// on none.
    Promote(DecideArgs),
    /// Record VARIANT as not promoted, with RUN's evidence and why.
    Reject(DecideArgs),
    /// Return to the version the current one replaced.
    Rollback(RollbackArgs),
}

#[derive(Debug, Args)]
struct AgentArg {
    /// Whose harness: each agent has its own (claude-code, codex, or gemini).
    #[arg(long, default_value = DEFAULT_AGENT_ID)]
    agent: String,
}

impl AgentArg {
    fn manifest(&self, ctx: &Ctx) -> Result<PathBuf, String> {
        flywheel_agents::default_registry()
            .get(&self.agent)
            .map_err(|e| e.to_string())?;
        Ok(harness::path_for(ctx.project.paths.root(), &self.agent))
    }
}

#[derive(Debug, Args)]
struct ViewArgs {
    #[command(flatten)]
    whose: AgentArg,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ProposeArgs {
    /// The run whose dev-split trials it reads.
    #[arg(long)]
    run: String,
    /// The candidate's name (evals/variants/NAME.toml).
    name: String,
    /// What it may change: rules or model.
    #[arg(long, default_value = "rules")]
    scope: String,
    /// The variant it starts from (default: the run's baseline, its first).
    #[arg(long, value_name = "LABEL")]
    baseline: Option<String>,
    /// The proposer's model.
    #[arg(long, default_value = "opus")]
    model: String,
    #[arg(long, default_value_t = 60)]
    max_turns: u32,
}

#[derive(Debug, Args)]
struct DecideArgs {
    /// The candidate variant's label in RUN.
    variant: String,
    #[arg(long)]
    run: String,
    /// The variant it is compared with (default: the run's first).
    #[arg(long, value_name = "LABEL")]
    baseline: Option<String>,
    /// Why (required to reject).
    #[arg(long)]
    why: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct RollbackArgs {
    #[command(flatten)]
    whose: AgentArg,
    #[arg(long, default_value = "rolled back by the operator")]
    why: String,
}

pub fn run_harness(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let argv = std::iter::once("fw harness".to_owned()).chain(args.iter().cloned());
    let cli = match HarnessCli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(e) => {
            let code = if e.use_stderr() { 2 } else { 0 };
            let text = e.render().to_string();
            if code == 0 {
                let _ = write!(out, "{text}");
            } else {
                let _ = write!(err, "{text}");
            }
            return code;
        }
    };
    let ctx = match Ctx::resolve() {
        Ok(ctx) => ctx,
        Err(message) => {
            let _ = writeln!(err, "fw harness: {message}");
            return 2;
        }
    };
    let result = match &cli.command {
        HarnessCommand::Show(a) => a
            .whose
            .manifest(&ctx)
            .and_then(|path| show(&path, a.json, out)),
        HarnessCommand::Log(a) => a
            .whose
            .manifest(&ctx)
            .and_then(|path| log(&path, a.json, out)),
        HarnessCommand::Propose(a) => propose(&ctx, a, out),
        HarnessCommand::Promote(a) => decide(&ctx, a, true, out),
        HarnessCommand::Reject(a) => decide(&ctx, a, false, out),
        HarnessCommand::Rollback(a) => a
            .whose
            .manifest(&ctx)
            .and_then(|path| rollback(&path, &a.why, out)),
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            let _ = writeln!(err, "fw harness: {message}");
            1
        }
    }
}

fn load(path: &Path) -> Result<Manifest, String> {
    Ok(Manifest::load_or_last_good(path)?.0.unwrap_or_default())
}

fn first_line(text: &str) -> &str {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
}

fn show(path: &Path, json: bool, out: &mut dyn Write) -> Result<i32, String> {
    let m = load(path)?;
    if json {
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string(&m).map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    match m.active() {
        Some(v) => {
            let _ = writeln!(
                out,
                "current: {} from {} (promoted {})",
                v.label(),
                v.variant.as_deref().unwrap_or("-"),
                v.promoted_at.format("%Y-%m-%d %H:%M")
            );
        }
        None => {
            let _ = writeln!(out, "current: the repo's own setup (no version promoted)");
        }
    }
    for v in m.versions.iter().rev() {
        let s = &v.setup;
        let _ = writeln!(
            out,
            "{} v{:<3} {}  model {}  env {}  rules {}",
            if m.current == Some(v.n) { "*" } else { " " },
            v.n,
            v.hash.get(..12).unwrap_or(&v.hash),
            s.model.as_deref().unwrap_or("-"),
            if s.env.is_empty() {
                "-".to_owned()
            } else {
                s.env.keys().cloned().collect::<Vec<_>>().join(",")
            },
            s.rules.as_deref().map_or_else(
                || "-".to_owned(),
                |r| format!("{} bytes: {}", r.len(), first_line(r))
            )
        );
    }
    Ok(0)
}

fn log(path: &Path, json: bool, out: &mut dyn Write) -> Result<i32, String> {
    let m = load(path)?;
    if json {
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string(&m.events).map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    if m.events.is_empty() {
        let _ = writeln!(out, "no harness decision yet");
    }
    for e in &m.events {
        let _ = writeln!(
            out,
            "{}  {:<11} {}{}  {}",
            e.at.format("%Y-%m-%d %H:%M"),
            e.kind.as_str(),
            match (e.kind, e.n) {
                (EventKind::Rejected, _) => String::new(),
                (_, Some(n)) => format!("-> v{n} "),
                (_, None) => "-> repo setup ".to_owned(),
            },
            e.variant.as_deref().unwrap_or(""),
            e.why
        );
    }
    Ok(0)
}

fn rollback(path: &Path, why: &str, out: &mut dyn Write) -> Result<i32, String> {
    let to = Manifest::update(path, |m| {
        let m = m.get_or_insert_with(Manifest::default);
        Ok((m.roll_back(EventKind::RolledBack, why)?, true))
    })?;
    let _ = writeln!(
        out,
        "harness: now {}; workers pick it up on their next cycle",
        to.map_or_else(|| "the repo's own setup".to_owned(), |n| format!("v{n}"))
    );
    Ok(0)
}

struct RunMaterial {
    report: EvalReport,
    trials: Vec<TrialRow>,
    variants: BTreeMap<String, ResolvedVariant>,
    set: SetManifest,
    baseline: String,
}

fn material(
    store: &EvalStore,
    evals: &Path,
    run: &str,
    baseline: Option<&str>,
) -> Result<RunMaterial, String> {
    let row = store.run(run).map_err(|e| e.to_string())?;
    let mut labels = store.run_variants(run).map_err(|e| e.to_string())?;
    labels.sort_by_key(|v| v.ordinal);
    let mut variants = BTreeMap::new();
    for v in &labels {
        let stored = store
            .variant(&v.variant_hash)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("variant {} is not in the store", v.label))?;
        let mut resolved: ResolvedVariant =
            serde_json::from_str(&stored.resolved_json).map_err(|e| e.to_string())?;
        resolved.name = v.label.clone();
        variants.insert(v.label.clone(), resolved);
    }
    let baseline = match baseline {
        Some(b) => b.to_owned(),
        None => labels
            .first()
            .map(|v| v.label.clone())
            .ok_or_else(|| format!("run {run} has no variants"))?,
    };
    if !variants.contains_key(&baseline) {
        return Err(format!("run {run} has no variant {baseline}"));
    }
    if row.set_version == 0 {
        return Err(format!(
            "run {run} replayed the draft {}: the harness reads runs of a frozen set (fw eval \
             set freeze NAME --split ...)",
            row.set_name
        ));
    }
    let set = SetDir::frozen(evals, &row.set_name, row.set_version)
        .load()
        .map_err(|e| e.to_string())?;
    if set.hash.as_deref() != Some(row.set_hash.as_str()) {
        return Err(format!(
            "{}@v{} no longer hashes to what run {run} recorded",
            row.set_name, row.set_version
        ));
    }
    let filter = Filter {
        tiers: None,
        baseline: Some(baseline.clone()),
    };
    let report = crate::hub_eval::report(store, evals, run, &filter)?;
    let trials = store.trials(run).map_err(|e| e.to_string())?;
    Ok(RunMaterial {
        report,
        trials,
        variants,
        set,
        baseline,
    })
}

fn render_evidence(e: &Evidence, out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "{} vs {} on run {} ({}, {} task(s)):",
        e.variant,
        e.baseline,
        e.run,
        e.set,
        e.tasks.len()
    );
    for f in &e.findings {
        let _ = writeln!(
            out,
            "  {}{:<8} {:<15} {:+.1} (CI {:+.1} to {:+.1}, MDE {:.1})",
            if f.primary { "*" } else { " " },
            f.metric,
            f.verdict,
            f.delta,
            f.ci_low,
            f.ci_high,
            f.mde
        );
    }
}

fn decide(ctx: &Ctx, a: &DecideArgs, promote_it: bool, out: &mut dyn Write) -> Result<i32, String> {
    let store = ctx.store()?;
    let m = material(&store, &ctx.evals, &a.run, a.baseline.as_deref())?;
    if a.variant == m.baseline {
        return Err(format!("{} is the run's baseline", a.variant));
    }
    let evidence = promote::evidence(&m.report, &m.baseline, &a.variant, &m.trials, &m.variants)?;
    let evidence_json = serde_json::to_value(&evidence).map_err(|e| e.to_string())?;
    let candidate = m
        .variants
        .get(&a.variant)
        .ok_or_else(|| format!("run {} has no variant {}", a.run, a.variant))?;
    let path = &harness::path_for(ctx.project.paths.root(), &candidate.agent);
    if !promote_it {
        let why = a
            .why
            .as_deref()
            .filter(|w| !w.trim().is_empty())
            .ok_or("--why: say why it is not promoted")?;
        Manifest::update(path, |m| {
            m.get_or_insert_with(Manifest::default).reject(
                &a.variant,
                why,
                Some(evidence_json.clone()),
            );
            Ok(((), true))
        })?;
        if a.json {
            let _ = writeln!(out, "{evidence_json}");
        } else {
            render_evidence(&evidence, out);
            let _ = writeln!(out, "rejected {}: {why}", a.variant);
        }
        return Ok(0);
    }
    let set = &m.set;
    let config_model = ctx.policy.as_ref().and_then(|p| p.model.as_deref());
    let baseline = &m.variants[&m.baseline];
    let why = a.why.clone().unwrap_or_else(|| {
        evidence
            .findings
            .iter()
            .filter(|f| f.primary)
            .map(|f| format!("{} {}", f.metric, f.verdict))
            .collect::<Vec<_>>()
            .join(", ")
    });
    let decided = Manifest::update(path, |m| {
        let manifest = m.get_or_insert_with(Manifest::default);
        let current = manifest.active().map(|v| v.setup.clone());
        match promote::decide(
            &evidence,
            baseline,
            candidate,
            &ctx.evals.join("blobs"),
            current.as_ref(),
            config_model,
            set,
        ) {
            Ok(setup) => {
                let label = manifest
                    .promote(
                        setup,
                        Some(a.variant.clone()),
                        Some(candidate.hash.clone()),
                        Some(evidence_json.clone()),
                        &why,
                    )?
                    .label();
                Ok((Ok(label), true))
            }
            Err(why) => Ok((Err(why), false)),
        }
    })?;
    let label = match decided {
        Ok(label) => label,
        Err(why) => {
            if !a.json {
                render_evidence(&evidence, out);
            }
            return Err(format!("not promoted: {why}"));
        }
    };
    if a.json {
        let _ = writeln!(out, "{evidence_json}");
    } else {
        render_evidence(&evidence, out);
        let _ = writeln!(
            out,
            "promoted {} as {label}; workers pick it up on their next cycle (fw harness \
             rollback returns)",
            a.variant
        );
    }
    Ok(0)
}

fn confine(ctx: &Ctx, staged: &Path) -> Result<(), String> {
    let mut roots = vec![
        ctx.project.paths.root().to_path_buf(),
        ctx.project.meta.path.clone(),
        ctx.project.meta.git_common_dir.clone(),
    ];
    if let Ok(home) = flywheel_orchestrator::home::Home::from_env() {
        roots.push(home.root().to_path_buf());
    }
    let deny: Vec<String> = roots
        .iter()
        .filter_map(|r| r.canonicalize().ok())
        .map(|r| format!("Read(/{}/**)", r.display()))
        .collect();
    let settings = serde_json::json!({ "permissions": { "deny": deny } });
    std::fs::create_dir_all(staged.join(".claude")).map_err(|e| e.to_string())?;
    std::fs::write(
        staged.join(".claude/settings.json"),
        serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for entry in std::fs::read_dir(from).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let target = to.join(entry.file_name());
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn stage(store: &EvalStore, evals: &Path, m: &RunMaterial, dir: &Path) -> Result<usize, String> {
    let dev: Vec<&TrialRow> = m
        .trials
        .iter()
        .filter(|t| t.oracle.is_some())
        .filter(|t| {
            m.set
                .tasks
                .iter()
                .any(|s| s.id == t.task_id && s.split == Split::Dev)
        })
        .collect();
    if dev.is_empty() {
        return Err(format!(
            "run {} graded no dev-split trial: the proposer reads dev only",
            m.report.run_id
        ));
    }
    let reviews: BTreeMap<String, _> = store
        .reviews(&m.report.run_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|r| (r.trial_id.clone(), r))
        .collect();
    let label_of: BTreeMap<&str, &str> = m
        .variants
        .iter()
        .map(|(label, v)| (v.hash.as_str(), label.as_str()))
        .collect();
    std::fs::create_dir_all(dir.join("trials")).map_err(|e| e.to_string())?;
    let mut index = String::from(
        "# Dev-split trials\n\n| trial | task | variant | oracle | cost | turns | attempts |\n\
         |---|---|---|---|---|---|---|\n",
    );
    let runs = evals.join("runs").join(&m.report.run_id).join("trials");
    for t in &dev {
        index.push_str(&format!(
            "| {} | {} | {} | {} | {}${:.2} | {} | {} |\n",
            t.trial_id,
            t.task_id,
            label_of.get(t.variant_hash.as_str()).unwrap_or(&"?"),
            t.oracle.as_deref().unwrap_or("-"),
            estimate_mark(t.cost_estimated(), t.cost_usd),
            t.cost_usd,
            t.turns,
            t.attempts
        ));
        let to = dir.join("trials").join(&t.trial_id);
        std::fs::create_dir_all(&to).map_err(|e| e.to_string())?;
        for file in ["checks.json", "oracle.log", "final.diff"] {
            let from = runs.join(&t.trial_id).join(file);
            if from.is_file() {
                std::fs::copy(&from, to.join(file)).map_err(|e| e.to_string())?;
            }
        }
        if let Some(r) = reviews.get(&t.trial_id) {
            let review = serde_json::json!({
                "verdict": r.verdict, "confidence": r.confidence, "notes": r.notes,
                "evidence": serde_json::from_str::<serde_json::Value>(&r.evidence_json)
                    .unwrap_or_default(),
            });
            std::fs::write(to.join("review.json"), review.to_string())
                .map_err(|e| e.to_string())?;
        }
    }
    std::fs::write(dir.join("index.md"), index).map_err(|e| e.to_string())?;
    Ok(dev.len())
}

fn propose(ctx: &Ctx, a: &ProposeArgs, out: &mut dyn Write) -> Result<i32, String> {
    let scope = Scope::parse(&a.scope)?;
    flywheel_eval::set::validate_name(&a.name)?;
    let variants_dir = ctx.evals.join("variants");
    let toml_path = variants_dir.join(format!("{}.toml", a.name));
    let rules_path = variants_dir.join(format!("{}.rules.md", a.name));
    for path in [&toml_path, &rules_path] {
        if path.exists() {
            return Err(format!("{} exists: pick another name", path.display()));
        }
    }
    let store = ctx.store()?;
    let m = material(&store, &ctx.evals, &a.run, a.baseline.as_deref())?;
    let base = &m.variants[&m.baseline];
    if scope == Scope::Model && !base.is_claude() {
        return Err(format!(
            "--scope model picks between Claude models, and {} runs {}: write a variant with the \
             model you want to try",
            m.baseline, base.agent
        ));
    }
    let base_file = variants_dir.join(format!("{}.toml", m.baseline));
    let base_text = std::fs::read_to_string(&base_file).map_err(|e| {
        format!(
            "the baseline's variant file {}: {e} (propose from a run whose baseline is a \
             variant file here)",
            base_file.display()
        )
    })?;
    let mut table: toml::Table = toml::from_str(&base_text).map_err(|e| e.to_string())?;
    let current = promote::setup_of(&m.variants[&m.baseline], &ctx.evals.join("blobs"))?;
    let kept = ctx
        .evals
        .join("runs")
        .join(&a.run)
        .join("proposals")
        .join(&a.name);
    if kept.exists() {
        return Err(format!("{} exists: pick another name", kept.display()));
    }
    let staged = std::env::temp_dir().join(format!(
        "fw-harness-propose-{}-{}",
        std::process::id(),
        a.name
    ));
    std::fs::create_dir(&staged).map_err(|e| format!("{}: {e}", staged.display()))?;
    let result = (|| {
        let n = stage(&store, &ctx.evals, &m, &staged)?;
        confine(ctx, &staged)?;
        let _ = writeln!(
            out,
            "reading {n} dev-split trial(s) of {} with {} (scope {})...",
            a.run, a.model, a.scope
        );
        let reader = flywheel_eval::review::AgentReader::new(&a.model, a.max_turns, None);
        let prompt = promote::proposer_prompt(scope, &current, &staged);
        let mut last = String::new();
        for _ in 0..2 {
            match flywheel_eval::review::Reader::read(&reader, &prompt, &staged).and_then(
                |answer| {
                    let _ = std::fs::write(staged.join("answer.md"), &answer);
                    promote::parse_proposal(&answer, scope)
                },
            ) {
                Ok(p) => return Ok((n, p)),
                Err(e) => last = e,
            }
        }
        Err(format!("no usable proposal: {last}"))
    })();
    let kept_copy = copy_dir(&staged, &kept);
    let _ = std::fs::remove_dir_all(&staged);
    kept_copy?;
    let (n, proposal) = result?;
    table.remove("name");
    match scope {
        Scope::Rules => {
            let rules_file = format!("{}.rules.md", a.name);
            std::fs::write(&rules_path, proposal.rules.clone().unwrap_or_default())
                .map_err(|e| e.to_string())?;
            table.insert("rules".into(), toml::Value::String(rules_file));
        }
        Scope::Model => {
            table.insert(
                "model".into(),
                toml::Value::String(proposal.model.clone().unwrap_or_default()),
            );
        }
    }
    let header: String = format!(
        "# Proposed by fw harness propose from run {} (dev split, {n} trials), brief {}.\n{}\n",
        a.run,
        &promote::proposer_hash()[..12],
        proposal
            .rationale
            .lines()
            .map(|l| format!("# {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let body = toml::to_string(&table).map_err(|e| e.to_string())?;
    std::fs::write(&toml_path, format!("{header}{body}")).map_err(|e| e.to_string())?;
    let _ = writeln!(out, "rationale: {}", proposal.rationale.trim());
    let _ = writeln!(
        out,
        "wrote {}\nnext: fw eval replay {} --split test --variant {} --variant {} -k 3",
        toml_path.display(),
        m.report.set,
        m.baseline,
        a.name
    );
    Ok(0)
}
