use crate::policy::WorkPolicy;
use std::path::{Path, PathBuf};

pub const SKILL_NAMES: [&str; 8] = [
    "fw-spec",
    "fw-plan",
    "fw-verify",
    "fw-retro",
    "fw-improve",
    "flywheel-ops",
    "fw-correct",
    "fw-parallel-retrofit",
];

pub const MANAGED_MARKER: &str = "<!-- managed-by: flywheel init -->";

pub const DEFAULT_SKILLS_ROOT: &str = ".claude/skills";

pub const SPECS_DIR_EXPR: &str = "$(fw project path --specs)";
pub const TASKS_DIR_EXPR: &str = "$(fw project path --tasks)";
pub const LOGS_DIR_EXPR: &str = "$(fw project path --logs)";
pub const AUDITS_DIR_EXPR: &str = "$(fw project path --root)/audits";
pub const PROPOSALS_DIR_EXPR: &str = "$(fw project path --root)/proposals";
pub const VERIFICATION_DIR_EXPR: &str = "$(fw project path --root)/verification";
pub const HELD_OUT_DIR_EXPR: &str = "$(fw project path --held-out)";
pub const WORKTREES_DIR_EXPR: &str = "$(fw project path --worktrees)";

macro_rules! skill_template {
    ($file:literal) => {
        include_str!(concat!("../skill_templates/", $file))
    };
}

pub fn template(name: &str) -> Option<&'static str> {
    Some(match name {
        "fw-spec" => skill_template!("fw-spec.md"),
        "fw-plan" => skill_template!("fw-plan.md"),
        "fw-verify" => skill_template!("fw-verify.md"),
        "fw-retro" => skill_template!("fw-retro.md"),
        "fw-improve" => skill_template!("fw-improve.md"),
        "flywheel-ops" => skill_template!("flywheel-ops.md"),
        "fw-correct" => skill_template!("fw-correct.md"),
        "fw-parallel-retrofit" => skill_template!("fw-parallel-retrofit.md"),
        "fw-plan-delivery-directory" => skill_template!("fw-plan-delivery-directory.md"),
        "fw-plan-delivery-github" => skill_template!("fw-plan-delivery-github.md"),
        _ => return None,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("unknown skill template {0:?}")]
    UnknownTemplate(String),
    #[error("skill template {name:?} rendered with an unbound placeholder near {near:?}__")]
    UnboundPlaceholder { name: String, near: String },
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl SkillError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        SkillError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRenderSettings {
    pub source_kind: String,
    pub github_repo: Option<String>,
    pub github_label: Option<String>,
}

impl Default for SkillRenderSettings {
    fn default() -> Self {
        Self {
            source_kind: "directory".to_owned(),
            github_repo: None,
            github_label: None,
        }
    }
}

pub fn settings_from_policy(policy: Option<&WorkPolicy>) -> SkillRenderSettings {
    let Some(policy) = policy else {
        return SkillRenderSettings::default();
    };
    SkillRenderSettings {
        source_kind: policy.source_kind.clone(),
        github_repo: policy.github_repo.clone(),
        github_label: policy.github_label.clone(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillInstallReport {
    pub created: Vec<PathBuf>,
    pub updated: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
}

fn read_template(name: &str) -> Result<&'static str, SkillError> {
    template(name).ok_or_else(|| SkillError::UnknownTemplate(name.to_owned()))
}

fn delivery_block(settings: &SkillRenderSettings) -> Result<String, SkillError> {
    if settings.source_kind == "github"
        && let (Some(repo), Some(label)) = (&settings.github_repo, &settings.github_label)
        && !repo.is_empty()
        && !label.is_empty()
    {
        let block = read_template("fw-plan-delivery-github")?
            .replace("__FW_GH_REPO__", repo)
            .replace("__FW_GH_LABEL__", label);
        return Ok(block.trim_end_matches('\n').to_owned());
    }
    Ok(read_template("fw-plan-delivery-directory")?
        .trim_end_matches('\n')
        .to_owned())
}

pub fn render_skill(name: &str, settings: &SkillRenderSettings) -> Result<String, SkillError> {
    if !SKILL_NAMES.contains(&name) {
        return Err(SkillError::UnknownTemplate(name.to_owned()));
    }
    let mut text = read_template(name)?.to_owned();
    if text.contains("__FW_DELIVERY__") {
        text = text.replace("__FW_DELIVERY__", &delivery_block(settings)?);
    }
    let replacements = [
        ("__FW_TASKS_DIR__", TASKS_DIR_EXPR),
        ("__FW_SPECS_DIR__", SPECS_DIR_EXPR),
        ("__FW_AUDITS_DIR__", AUDITS_DIR_EXPR),
        ("__FW_PROPOSALS_DIR__", PROPOSALS_DIR_EXPR),
        ("__FW_LOGS_DIR__", LOGS_DIR_EXPR),
        ("__FW_VERIFICATION_DIR__", VERIFICATION_DIR_EXPR),
        ("__FW_HELD_OUT_DIR__", HELD_OUT_DIR_EXPR),
        ("__FW_WORKTREES_DIR__", WORKTREES_DIR_EXPR),
    ];
    for (token, value) in &replacements {
        text = text.replace(token, value);
    }
    if let Some(idx) = text.find("__FW_") {
        let leftover: Vec<&str> = text[idx..].splitn(3, "__").collect();
        let near = leftover[..leftover.len().min(2)].join("__");
        return Err(SkillError::UnboundPlaceholder {
            name: name.to_owned(),
            near,
        });
    }
    Ok(text)
}

pub fn install_skills(
    dest_root: impl AsRef<Path>,
    settings: &SkillRenderSettings,
    names: &[&str],
) -> Result<SkillInstallReport, SkillError> {
    let dest_root = dest_root.as_ref();
    let mut report = SkillInstallReport::default();
    for name in names {
        let target = dest_root.join(name).join("SKILL.md");
        let rendered = render_skill(name, settings)?;
        if !target.exists() {
            let parent = target.parent().unwrap_or(dest_root);
            std::fs::create_dir_all(parent).map_err(|e| SkillError::io(parent, e))?;
            std::fs::write(&target, &rendered).map_err(|e| SkillError::io(&target, e))?;
            report.created.push(target);
            continue;
        }
        let existing = std::fs::read_to_string(&target).map_err(|e| SkillError::io(&target, e))?;
        if !existing.contains(MANAGED_MARKER) {
            report.skipped.push(target);
            continue;
        }
        if existing != rendered {
            std::fs::write(&target, &rendered).map_err(|e| SkillError::io(&target, e))?;
        }
        report.updated.push(target);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn github_settings() -> SkillRenderSettings {
        SkillRenderSettings {
            source_kind: "github".to_owned(),
            github_repo: Some("octo/widgets".to_owned()),
            github_label: Some("flywheel".to_owned()),
        }
    }

    const HARD_CODED: [&str; 7] = [
        ".flywheel/specs",
        ".flywheel/tasks",
        ".flywheel/flywheel.sqlite",
        ".flywheel/verification",
        ".flywheel/audits",
        ".flywheel/proposals",
        ".flywheel/logs",
    ];

    #[test]
    fn every_skill_renders_with_default_settings() {
        let settings = SkillRenderSettings::default();
        for name in SKILL_NAMES {
            let text = render_skill(name, &settings).unwrap();
            assert!(text.starts_with("---\n"), "{name}");
            assert!(text.contains(&format!("name: {name}")), "{name}");
            assert!(text.contains(MANAGED_MARKER), "{name}");
            assert!(!text.contains("__FW_"), "{name} leaked a placeholder");
        }
    }

    #[test]
    fn render_resolves_dirs_through_fw_project_path() {
        let settings = SkillRenderSettings::default();
        let plan = render_skill("fw-plan", &settings).unwrap();
        assert!(plan.contains("$(fw project path --tasks)/active/"));
        assert!(plan.contains("$(fw project path --specs)/"));
        let spec = render_skill("fw-spec", &settings).unwrap();
        assert!(spec.contains("$(fw project path --specs)/NNNNN-FEATURE-<name>.md"));
        assert!(spec.contains("$(fw project path --specs)/archive/[0-9]*-FEATURE-*.md"));
        let retro = render_skill("fw-retro", &settings).unwrap();
        assert!(retro.contains("$(fw project path --root)/audits/"));
        assert!(retro.contains("$(fw project path --logs)/runs/"));
        let improve = render_skill("fw-improve", &settings).unwrap();
        assert!(improve.contains("$(fw project path --root)/proposals/"));
        let verify = render_skill("fw-verify", &settings).unwrap();
        assert!(verify.contains("$(fw project path --tasks)/active/"));
        assert!(verify.contains("$(fw project path --specs)/"));
        assert!(verify.contains("$(fw project path --root)/verification/<spec>/"));
        assert!(verify.contains("$(fw project path --held-out)"));
        let ops = render_skill("flywheel-ops", &settings).unwrap();
        assert!(ops.contains("$(fw project path --worktrees)"));
    }

    #[test]
    fn no_rendered_skill_hard_codes_a_repo_state_path() {
        for settings in [SkillRenderSettings::default(), github_settings()] {
            for name in SKILL_NAMES {
                let text = render_skill(name, &settings).unwrap();
                for path in HARD_CODED {
                    assert!(!text.contains(path), "{name} names {path}");
                }
            }
        }
    }

    #[test]
    fn fw_verify_instructs_held_out_registration_and_keeps_fence() {
        let text = render_skill("fw-verify", &SkillRenderSettings::default()).unwrap();
        assert!(!text.contains("[held_out]"));
        assert!(text.contains("<held-out-root>/<task_id>.json"));
        assert!(text.contains("KEYED BY the owning task id"));
        assert!(text.contains("ABSOLUTE OPERATOR PATH"));
        assert!(text.contains("wire it as an in-repo `command` grader"));
        assert!(text.contains("never a commit into the tracked tree"));
        assert!(text.contains("DIFFERENT, sanctioned"));
        assert!(!text.contains("__FW_"));
    }

    #[test]
    fn flywheel_ops_is_shipped_and_renders_operability_runbook() {
        assert!(SKILL_NAMES.contains(&"flywheel-ops"));
        let text = render_skill("flywheel-ops", &SkillRenderSettings::default()).unwrap();
        assert!(text.starts_with("---\n"));
        assert!(text.contains("name: flywheel-ops"));
        assert!(text.contains(MANAGED_MARKER));
        assert!(!text.contains("__FW_"));
        assert!(text.contains("fw worker"));
        assert!(text.contains("status --rollup"));
        assert!(text.contains("parked"));
        assert!(text.contains("stranded"));
        assert!(text.contains("fw docs"));
    }

    #[test]
    fn fw_parallel_retrofit_takes_only_the_guide_link_and_stays_concise() {
        let raw = template("fw-parallel-retrofit").unwrap();
        assert!(
            raw.lines().count() <= 40,
            "fw-parallel-retrofit is {} lines; keep it at 40 or fewer",
            raw.lines().count()
        );
        let text = render_skill("fw-parallel-retrofit", &SkillRenderSettings::default()).unwrap();
        for needle in [
            "name: fw-parallel-retrofit",
            "argument-hint: <guide-url>",
            "Guide:\n$ARGUMENTS\n",
            "If no guide link was given above, stop and ask for it.",
            "retrofit order",
            MANAGED_MARKER,
        ] {
            assert!(
                text.contains(needle),
                "fw-parallel-retrofit lacks {needle:?}"
            );
        }
    }

    #[test]
    fn fw_correct_stays_concise_and_names_its_sources() {
        let raw = template("fw-correct").unwrap();
        assert!(
            raw.lines().count() <= 60,
            "fw-correct is {} lines; keep it at 60 or fewer",
            raw.lines().count()
        );
        let text = render_skill("fw-correct", &SkillRenderSettings::default()).unwrap();
        for needle in [
            "fw hub tail --kind turn.started --json",
            "fw hub tail --kind tool.started --json",
            "fw hub search",
            "fw hub decisions",
            "fw hub rulings --unenforced",
            "record_ruling",
            "$(fw project path --root)/audits/",
        ] {
            assert!(text.contains(needle), "fw-correct lacks {needle}");
        }
    }

    #[test]
    fn render_github_source_swaps_delivery_block() {
        let text = render_skill("fw-plan", &github_settings()).unwrap();
        assert!(text.contains("gh issue create"));
        assert!(text.contains("octo/widgets"));
        assert!(text.contains("WORK ITEMS ARE GITHUB ISSUES"));
        assert!(!text.contains("CHOOSE PHASE DIRECTORY"));

        let directory = render_skill("fw-plan", &SkillRenderSettings::default()).unwrap();
        assert!(!directory.contains("gh issue create"));
        assert!(directory.contains("CHOOSE PHASE DIRECTORY"));
    }

    #[test]
    fn github_source_without_repo_or_label_falls_back_to_directory_block() {
        let settings = SkillRenderSettings {
            source_kind: "github".to_owned(),
            github_repo: Some("octo/widgets".to_owned()),
            github_label: None,
        };
        let text = render_skill("fw-plan", &settings).unwrap();
        assert!(!text.contains("gh issue create"));
        assert!(text.contains("CHOOSE PHASE DIRECTORY"));
    }

    #[test]
    fn render_unknown_name_fails() {
        let err = render_skill("fw-nope", &SkillRenderSettings::default()).unwrap_err();
        assert!(matches!(err, SkillError::UnknownTemplate(ref n) if n == "fw-nope"));
        assert_eq!(err.to_string(), "unknown skill template \"fw-nope\"");
        assert!(template("fw-nope").is_none());
    }

    #[test]
    fn unbound_placeholder_error_names_the_token() {
        let err = SkillError::UnboundPlaceholder {
            name: "fw-x".to_owned(),
            near: "__FW_NOPE".to_owned(),
        };
        assert_eq!(
            err.to_string(),
            "skill template \"fw-x\" rendered with an unbound placeholder near \"__FW_NOPE\"__"
        );
    }

    #[test]
    fn settings_from_policy_binds_the_source() {
        let policy = WorkPolicy {
            source_kind: "github".to_owned(),
            github_repo: Some("octo/widgets".to_owned()),
            github_label: Some("flywheel".to_owned()),
            tasks_dir: Some(PathBuf::from("custom/tasks")),
            db_path: Some(PathBuf::from("state/flywheel.sqlite")),
            ..WorkPolicy::default()
        };
        assert_eq!(settings_from_policy(Some(&policy)), github_settings());
        assert_eq!(settings_from_policy(None), SkillRenderSettings::default());
        let text = render_skill("fw-retro", &settings_from_policy(Some(&policy))).unwrap();
        assert!(!text.contains("custom/tasks"));
        assert!(!text.contains("state/"));
    }

    #[test]
    fn install_creates_then_updates_managed_files() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join(".claude").join("skills");
        let first = install_skills(&root, &SkillRenderSettings::default(), &SKILL_NAMES).unwrap();
        assert_eq!(first.created.len(), SKILL_NAMES.len());
        assert!(first.updated.is_empty());
        assert!(first.skipped.is_empty());
        for name in SKILL_NAMES {
            assert!(root.join(name).join("SKILL.md").is_file());
        }

        let second = install_skills(&root, &github_settings(), &SKILL_NAMES).unwrap();
        assert!(second.created.is_empty());
        assert_eq!(second.updated.len(), SKILL_NAMES.len());
        let plan = std::fs::read_to_string(root.join("fw-plan").join("SKILL.md")).unwrap();
        assert!(plan.contains("gh issue create"));

        let third = install_skills(&root, &github_settings(), &SKILL_NAMES).unwrap();
        assert_eq!(third.updated.len(), SKILL_NAMES.len());
    }

    #[test]
    fn install_skips_user_owned_files() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join(".claude").join("skills");
        install_skills(&root, &SkillRenderSettings::default(), &SKILL_NAMES).unwrap();
        let target = root.join("fw-plan").join("SKILL.md");
        let owned = std::fs::read_to_string(&target)
            .unwrap()
            .replace(&format!("{MANAGED_MARKER}\n"), "");
        std::fs::write(&target, &owned).unwrap();

        let report = install_skills(&root, &github_settings(), &SKILL_NAMES).unwrap();
        assert!(report.skipped.contains(&target));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), owned);
        assert_eq!(report.updated.len(), SKILL_NAMES.len() - 1);
    }

    #[test]
    fn install_honors_an_explicit_name_subset() {
        let dir = TempDir::new().unwrap();
        let report =
            install_skills(dir.path(), &SkillRenderSettings::default(), &["fw-spec"]).unwrap();
        assert_eq!(report.created.len(), 1);
        assert!(dir.path().join("fw-spec").join("SKILL.md").is_file());
        assert!(!dir.path().join("fw-plan").exists());
        let err =
            install_skills(dir.path(), &SkillRenderSettings::default(), &["fw-nope"]).unwrap_err();
        assert!(matches!(err, SkillError::UnknownTemplate(_)));
    }
}
