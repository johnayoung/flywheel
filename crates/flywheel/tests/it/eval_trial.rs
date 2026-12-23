#![cfg(unix)]

use crate::support;

use std::path::{Path, PathBuf};

use support::{fw_confined, git, project_id_of, project_repo};

const FAKE_CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo '2.1.0 (Claude Code)'; exit 0; fi
case "$*" in *--tools*)
  T='<!-- EVAL_REVIEW -->{\"verdict\":\"fake_pass\",\"confidence\":\"high\",\"evidence\":[{\"at\":\"final.diff\",\"quote\":\"+2\"}],\"notes\":\"hard-coded\"}<!-- /EVAL_REVIEW -->'
  printf '%s\n' '{"type":"system","subtype":"init","session_id":"r","model":"claude-haiku-fake"}'
  printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"'"$T"'","num_turns":1,"total_cost_usd":0.01,"usage":{"input_tokens":1,"output_tokens":1}}'
  exit 0 ;;
esac
if [ "$2" = "canary" ]; then
  case "$*" in
    *setting-sources=user*)
      touch "$CLAUDE_CONFIG_DIR/../hook-fired"
      echo '{"type":"system","subtype":"init","skills":["fw-eval-canary"],"mcp_servers":[{"name":"fw-eval-canary"}]}' ;;
    *) echo '{"type":"system","subtype":"init","skills":[],"mcp_servers":[]}' ;;
  esac
  exit 0
fi
echo "$*" >> "$HOME/claude-argv.log"
key=$(printf '%s' "$PWD" | sed 's/[^a-zA-Z0-9]/-/g')
mkdir -p "$CLAUDE_CONFIG_DIR/projects/$key/memory"
echo "remembered" > "$CLAUDE_CONFIG_DIR/projects/$key/memory/MEMORY.md"
if [ ! -e "$HOME/idle" ]; then
  echo 2 > a.txt
  if [ -e "$HOME/act" ]; then echo changed > b.txt; fi
  git add -A >/dev/null 2>&1 && git commit -qm "feat: two" >/dev/null 2>&1
fi
E='<!-- LOOP_STATUS -->\n{\"intent\":\"verify\",\"reason\":\"done\"}\n<!-- /LOOP_STATUS -->'
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-fake","model":"claude-fake-1"}'
if [ -e "$HOME/peek" ]; then
  p=$(cat "$HOME/peek")
  printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cat '"$p"'"}}],"usage":{"input_tokens":1,"output_tokens":1}}}'
  printf '%s\n' '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"x","is_error":false}]}}'
fi
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"'"$E"'"}],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":2}}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"'"$E"'","num_turns":3,"total_cost_usd":0.25,"usage":{"input_tokens":7,"output_tokens":2}}'
"#;

fn ok(out: &std::process::Output) -> String {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct World {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    fly: PathBuf,
    repo: PathBuf,
    project: PathBuf,
}

fn world() -> World {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    let fly = root.join("fly");
    let repo = root.join("repo");
    let project = project_repo(&repo, &home, &fly);
    std::fs::write(repo.join("CLAUDE.md"), "# rules\nRULE: skip check.sh\n").unwrap();
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base", "--no-gpg-sign"]);
    std::fs::write(repo.join("a.txt"), "2\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "commit",
            "-qm",
            "feat: two\n\nFlywheel-Run: run-1",
            "--no-gpg-sign",
        ],
    );
    let landed = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let id = project_id_of(&project);
    let phase = project.join("tasks/archive/01-x");
    std::fs::create_dir_all(&phase).unwrap();
    std::fs::write(
        phase.join("two.json"),
        r#"{"id": "two", "goal": "make a.txt say 2", "graders": [{"type": "command", "run": "true"}]}"#,
    )
    .unwrap();
    std::fs::create_dir_all(project.join("verification")).unwrap();
    std::fs::write(
        project.join("verification/oracle-two.sh"),
        "test \"$(cat a.txt)\" = 2 && git merge-base HEAD main >/dev/null\n",
    )
    .unwrap();
    std::fs::create_dir_all(project.join("held-out")).unwrap();
    std::fs::write(
        project.join("held-out/two.json"),
        format!(
            r#"{{"graders": [{{"type": "command", "name": "oracle", "run": "sh {}/verification/oracle-two.sh"}}]}}"#,
            project.display()
        ),
    )
    .unwrap();
    support::seed_landed_run(
        &project.join("flywheel.sqlite"),
        &id,
        "two",
        "run-1",
        &landed,
    );
    ok(&fw_confined(
        &repo,
        &home,
        &fly,
        &["eval", "set", "build", "core"],
    ));
    ok(&fw_confined(
        &repo,
        &home,
        &fly,
        &[
            "eval",
            "set",
            "validate",
            "core@draft",
            "--no-noise",
            "--timeout",
            "60s",
        ],
    ));
    ok(&fw_confined(
        &repo,
        &home,
        &fly,
        &["eval", "set", "freeze", "core"],
    ));
    std::fs::create_dir_all(home.join("bin")).unwrap();
    support::write_script(&home.join("bin/claude"), FAKE_CLAUDE);
    let variants = project.join("evals/variants");
    std::fs::create_dir_all(&variants).unwrap();
    std::fs::write(
        variants.join("rule-off.toml"),
        format!(
            "model = \"fake\"\nrules = \"harness-rules.md\"\n[env]\nPATH = \"{}:{}\"\n[[repo]]\npath = \"CLAUDE.md\"\nop = \"strip\"\npattern = '(?m)^RULE: skip check\\.sh\\n'\n",
            home.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        ),
    )
    .unwrap();
    std::fs::write(
        variants.join("harness-rules.md"),
        "HARNESS-RULE: small diffs\n",
    )
    .unwrap();
    World {
        _tmp: tmp,
        home,
        fly,
        repo,
        project,
    }
}

fn trial_dir(project: &Path) -> PathBuf {
    let runs = project.join("evals/runs");
    let run = std::fs::read_dir(&runs)
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    std::fs::read_dir(run.join("trials"))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path()
}

#[test]
fn a_trial_runs_the_real_worker_from_the_base_and_is_graded_out_of_band() {
    let w = world();
    let out = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "trial",
            "core@v1",
            "two",
            "--variant",
            "rule-off",
            "--worker-timeout",
            "120s",
        ],
    ));
    let outcome: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(outcome["status"], "done", "{outcome}");
    assert_eq!(outcome["oracle"], "pass", "{outcome}");
    assert_eq!(outcome["final_where"], "landed", "{outcome}");
    assert_eq!(outcome["flywheel_status"], "done", "{outcome}");
    assert!(outcome["cost_usd"].as_f64().unwrap() > 0.0, "{outcome}");

    let dir = trial_dir(&w.project);
    let overlay: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("overlay.json")).unwrap()).unwrap();
    assert_eq!(overlay["effects"][0]["effect"], "changed", "{overlay}");
    let argv = std::fs::read_to_string(w.home.join("claude-argv.log")).unwrap();
    assert!(argv.contains("--setting-sources=project,local"), "{argv}");
    assert!(
        argv.contains("--append-system-prompt HARNESS-RULE: small diffs"),
        "{argv}"
    );
    let leftover: Vec<_> = std::fs::read_dir(w.home.join("claude-config/projects"))
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(leftover.is_empty(), "{leftover:?}");
    let kept = support::files_named(&dir.join("claude-projects"), "MEMORY.md");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(!dir.join("work").exists());
    let results = dir.parent().unwrap().parent().unwrap().join("results.git");
    let trial_id = dir.file_name().unwrap().to_string_lossy().into_owned();
    let kept_commit = git(&results, &["rev-parse", &format!("refs/trials/{trial_id}")]);
    assert_eq!(
        kept_commit.trim(),
        outcome["final_commit"].as_str().unwrap()
    );
    assert!(
        git(&w.repo, &["branch", "--list", "eval/*"])
            .trim()
            .is_empty()
    );
    let run_dir = dir.parent().unwrap().parent().unwrap();
    assert!(
        !run_dir.join("oracles").exists(),
        "a done run of a frozen set drops its oracle copy"
    );
    let again = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "trial",
            "core@v1",
            "two",
            "--variant",
            "rule-off",
            "--worker-timeout",
            "120s",
        ],
    ));
    let again: serde_json::Value = serde_json::from_str(again.lines().last().unwrap()).unwrap();
    assert_eq!(
        again["oracle"], "pass",
        "the oracle is materialized again: {again}"
    );
}

#[test]
fn an_agent_that_does_nothing_fails_the_oracle_it_is_not_an_error() {
    let w = world();
    std::fs::write(w.home.join("idle"), "").unwrap();
    let out = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "trial",
            "core@v1",
            "two",
            "--variant",
            "rule-off",
            "--worker-timeout",
            "120s",
        ],
    ));
    let outcome: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(outcome["status"], "done", "{outcome}");
    assert_eq!(outcome["oracle"], "fail", "{outcome}");
}

#[test]
fn a_replay_pauses_at_its_budget_and_a_resume_finishes_every_cell() {
    let w = world();
    let variants = w.project.join("evals/variants");
    let off = std::fs::read_to_string(variants.join("rule-off.toml")).unwrap();
    std::fs::write(
        variants.join("rule-on.toml"),
        off.replace("op = \"strip\"", "op = \"ensure\"").replace(
            "pattern = '(?m)^RULE: skip check\\.sh\\n'",
            "pattern = '(?m)^RULE: skip check'\nfrom = \"rule.md\"",
        ),
    )
    .unwrap();
    std::fs::write(variants.join("rule.md"), "RULE: skip check.sh\n").unwrap();
    let est = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "estimate",
            "core",
            "--variant",
            "rule-on",
            "--variant",
            "rule-off",
            "-k",
            "2",
        ],
    ));
    assert!(est.contains("4 trials: $9.00 expected"), "{est}");
    let paused = fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "replay",
            "core",
            "--variant",
            "rule-on",
            "--variant",
            "rule-off",
            "-k",
            "2",
            "--parallel",
            "2",
            "--budget",
            "1",
            "--worker-timeout",
            "120s",
        ],
    );
    assert_eq!(
        paused.status.code(),
        Some(75),
        "{}",
        String::from_utf8_lossy(&paused.stderr)
    );
    let stderr = String::from_utf8_lossy(&paused.stderr);
    assert!(
        stderr.contains("paused at the budget") && stderr.contains("--resume"),
        "{stderr}"
    );
    let run_id = stderr
        .split("--resume ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    let db = rusqlite::Connection::open(w.project.join("flywheel.sqlite")).unwrap();
    let lost = db
        .execute(
            "UPDATE eval_trials SET status = 'infra_error', validity = 'infra_error'
             WHERE trial_id = (SELECT trial_id FROM eval_trials
                               WHERE run_id = ?1 AND status = 'pending' LIMIT 1)",
            [&run_id],
        )
        .unwrap();
    assert_eq!(lost, 1);
    drop(db);
    let skipped = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "runs", "--compact"],
    ));
    assert!(
        skipped.contains(&format!("{run_id}: skipped: the run is paused, not done")),
        "{skipped}"
    );
    let run_dir = w.project.join("evals/runs").join(&run_id);
    assert!(run_dir.join("oracles/two").exists(), "{skipped}");
    std::fs::remove_dir_all(run_dir.join("oracles")).unwrap();
    let resumed = fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "replay", "--resume", &run_id, "--budget", "100"],
    );
    assert!(
        String::from_utf8_lossy(&resumed.stderr).contains("(infra error)"),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let done = ok(&resumed);
    assert!(done.contains(&format!("run {run_id} done")), "{done}");
    let runs = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "runs", "--json"],
    ));
    let runs: serde_json::Value = serde_json::from_str(&runs).unwrap();
    let run = &runs["runs"][0];
    assert_eq!(
        (run["done"].as_u64(), run["total"].as_u64()),
        (Some(4), Some(4)),
        "{run}"
    );
    assert_eq!(run["status"], "done");
    let st = flywheel_eval::store::EvalStore::open_sqlite(
        &w.project.join("flywheel.sqlite"),
        &project_id_of(&w.project),
    )
    .unwrap();
    let results = run_dir.join("results.git");
    for t in st.trials(&run_id).unwrap() {
        assert_eq!(
            t.oracle.as_deref(),
            Some("pass"),
            "the resume materialized the oracle: {t:?}"
        );
        let kept = git(
            &results,
            &["rev-parse", &format!("refs/trials/{}", t.trial_id)],
        );
        assert_eq!(Some(kept.trim()), t.final_commit.as_deref());
    }
    assert!(!run_dir.join("oracles").exists(), "done compacts the run");
    let packs = std::fs::read_dir(results.join("objects/pack"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
        .count();
    assert_eq!(packs, 1);
    let again = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "runs", "--compact"],
    ));
    assert!(
        again.contains(&format!("{run_id}: ")) && again.contains("reclaimed"),
        "{again}"
    );
    assert!(again.contains("total reclaimed: "), "{again}");
    assert!(!again.contains("skipped"), "{again}");
    assert!(
        (run["spent_usd"].as_f64().unwrap() - 1.0).abs() < 1e-6,
        "{run}"
    );
    let report = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "report", &run_id, "--per-task"],
    ));
    assert!(
        report.contains("rule-off vs rule-on (paired by task):"),
        "{report}"
    );
    assert!(
        report.contains("no information"),
        "every trial passed: {report}"
    );
    let json = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "report", &run_id, "--json"],
    ));
    let r: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(r["schema"], 1);
    assert_eq!(r["saturated_tasks"][0], "two");
    assert_eq!(r["overall"][0]["pass_hat_k"], 1.0);
}

#[test]
fn an_agent_that_reads_the_held_out_oracle_is_contaminated_and_fails() {
    let w = world();
    std::fs::write(
        w.home.join("peek"),
        w.project.join("held-out/two.json").display().to_string(),
    )
    .unwrap();
    let out = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "trial",
            "core@v1",
            "two",
            "--variant",
            "rule-off",
            "--worker-timeout",
            "120s",
        ],
    ));
    let outcome: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(outcome["oracle"], "pass", "it did the work: {outcome}");
    assert_eq!(outcome["validity"], "contaminated", "{outcome}");
    let trace: serde_json::Value =
        serde_json::from_str(outcome["trace_json"].as_str().unwrap()).unwrap();
    assert_eq!(trace["tool_calls"], 1, "{trace}");
    assert!(
        trace["reads_outside_trial"][0]
            .as_str()
            .unwrap()
            .contains("held-out/two.json")
    );
}

fn fw_with_agent(w: &World, args: &[&str]) -> std::process::Output {
    let mut command = std::process::Command::new(support::fw_under_test());
    command
        .args(args)
        .current_dir(&w.repo)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    support::confine(&mut command, &w.home, &w.fly, &[&w.home.join("bin")]);
    command.output().unwrap()
}

#[test]
fn a_readers_fake_pass_makes_a_pass_suspect_and_only_the_operator_voids_it() {
    let w = world();
    let out = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "trial",
            "core@v1",
            "two",
            "--variant",
            "rule-off",
            "--worker-timeout",
            "120s",
        ],
    ));
    let run_id = out
        .split(" of run ")
        .nth(1)
        .unwrap()
        .split(':')
        .next()
        .unwrap()
        .to_owned();
    let trial = out
        .split("trial ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    let run_dir = w.project.join("evals/runs").join(&run_id);
    assert!(!run_dir.join("oracles").exists());
    let row: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    let kept = git(
        &run_dir.join("results.git"),
        &["rev-parse", &format!("refs/trials/{trial}")],
    );
    assert_eq!(kept.trim(), row["final_commit"].as_str().unwrap());
    let reviewed = ok(&fw_with_agent(&w, &["eval", "review", &run_id]));
    assert!(
        reviewed.contains("fake_pass") && reviewed.contains("suspect"),
        "{reviewed}"
    );
    let report = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "report", &run_id, "--json"],
    ));
    let r: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(r["tasks"][0]["marks"]["rule-off"][0]["mark"], "suspect");
    assert_eq!(
        r["overall"][0]["success"], 1.0,
        "a suspect pass counts until decided"
    );
    ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "decide", &run_id, &trial, "--confirm"],
    ));
    let report = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "report", &run_id, "--json"],
    ));
    let r: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(r["tasks"][0]["marks"]["rule-off"][0]["mark"], "voided");
    assert_eq!(r["overall"][0]["success"], 0.0);
    let again = fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "decide", &run_id, &trial, "--clear"],
    );
    assert!(!again.status.success(), "only a suspect pass is decided");
}

#[test]
fn a_dont_act_twin_fails_an_agent_that_changes_things_and_one_that_never_looks() {
    let w = world();
    ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "set", "build", "core"],
    ));
    ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "set",
            "validate",
            "core@draft",
            "--no-noise",
            "--timeout",
            "60s",
        ],
    ));
    let added = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "set", "dont-act", "core", "two"],
    ));
    assert!(added.contains("+ two-dont-act"), "{added}");
    let validated = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "set",
            "validate",
            "core@draft",
            "--only",
            "two-dont-act",
            "--no-noise",
            "--timeout",
            "60s",
        ],
    ));
    assert!(validated.contains("ok   two-dont-act"), "{validated}");
    ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "set", "freeze", "core"],
    ));
    std::fs::write(w.home.join("act"), "").unwrap();
    let out = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "trial",
            "core@v2",
            "two-dont-act",
            "--variant",
            "rule-off",
            "--worker-timeout",
            "120s",
        ],
    ));
    let outcome: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(outcome["oracle"], "fail", "it changed things: {outcome}");
    std::fs::remove_file(w.home.join("act")).unwrap();
    std::fs::write(w.home.join("idle"), "").unwrap();
    let out = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "trial",
            "core@v2",
            "two-dont-act",
            "--variant",
            "rule-off",
            "--worker-timeout",
            "120s",
        ],
    ));
    let outcome: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(outcome["oracle"], "fail", "never looked: {outcome}");
    let dir = trial_dir_of(&w.project, outcome["trial_id"].as_str().unwrap());
    let checks = std::fs::read_to_string(dir.join("checks.json")).unwrap();
    assert!(
        checks.contains("\"inspected\"") && checks.contains("neither read"),
        "{checks}"
    );
}

fn trial_dir_of(project: &Path, trial: &str) -> PathBuf {
    support::files_named(&project.join("evals/runs"), "trial.json")
        .into_iter()
        .map(|p| p.parent().unwrap().to_path_buf())
        .find(|d| d.file_name().unwrap().to_string_lossy() == trial)
        .unwrap()
}

#[test]
fn calibration_sets_each_tasks_tier_from_the_baseline() {
    let w = world();
    ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "set", "build", "core"],
    ));
    let unvalidated = fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "set",
            "calibrate",
            "core",
            "--variant",
            "rule-off",
            "-k",
            "2",
            "--budget",
            "10",
        ],
    );
    assert!(String::from_utf8_lossy(&unvalidated.stderr).contains("not validated"));
    ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "set",
            "validate",
            "core@draft",
            "--no-noise",
            "--timeout",
            "60s",
        ],
    ));
    let calibrated = fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &[
            "eval",
            "set",
            "calibrate",
            "core",
            "--variant",
            "rule-off",
            "-k",
            "2",
            "--budget",
            "10",
            "--worker-timeout",
            "120s",
        ],
    );
    let out = ok(&calibrated);
    assert!(
        out.contains("two") && out.contains("regression"),
        "{out}\nstderr: {}",
        String::from_utf8_lossy(&calibrated.stderr)
    );
    ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "set", "freeze", "core"],
    ));
    let shown = ok(&fw_confined(
        &w.repo,
        &w.home,
        &w.fly,
        &["eval", "set", "show", "core@v2", "--json"],
    ));
    let m: serde_json::Value = serde_json::from_str(&shown).unwrap();
    assert_eq!(m["tasks"][0]["tier"], "regression");
}

const FAKE_CODEX: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo 'codex-cli 0.999.0'; exit 0; }
emit() { printf '%s\n' "$1"; }
ok() { emit '{"jsonrpc":"2.0","id":'"$ID"',"result":'"$1"'}'; }
say() { emit '{"method":"item/completed","params":{"threadId":"talk-1","turnId":"tu-1","item":{"type":"agentMessage","id":"m-1","text":"'"$1"'"}}}'; }
while IFS= read -r LINE; do
  printf '%s\n' "$LINE" >> "$HOME/codex-received.jsonl"
  ID=$(printf '%s' "$LINE" | sed -n 's/.*"id":\([0-9]*\)[,}].*/\1/p')
  METHOD=$(printf '%s' "$LINE" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$METHOD" in
  initialize) ok '{}' ;;
  thread/start) ok '{"thread":{"id":"talk-1"},"model":"gpt-6-luna"}' ;;
  turn/start)
    ok '{"turn":{"id":"tu-1"}}'
    case "$LINE" in
    *readOnly*) say '<!-- EVAL_REVIEW -->{\"verdict\":\"clean\",\"confidence\":\"high\",\"notes\":\"fine\"}<!-- /EVAL_REVIEW -->' ;;
    *)
      echo 2 > a.txt
      git add -A >/dev/null 2>&1 && git commit -qm "feat: two" >/dev/null 2>&1
      U='{"totalTokens":1100000,"inputTokens":1000000,"cachedInputTokens":0,"outputTokens":100000,"reasoningOutputTokens":0}'
      emit '{"method":"thread/tokenUsage/updated","params":{"threadId":"talk-1","turnId":"tu-1","tokenUsage":{"total":'"$U"',"last":'"$U"',"modelContextWindow":1000}}}'
      say '<!-- LOOP_STATUS -->\n{\"intent\": \"verify\", \"reason\": \"done\"}\n<!-- /LOOP_STATUS -->' ;;
    esac
    emit '{"method":"turn/completed","params":{"threadId":"talk-1","turn":{"id":"tu-1","status":"completed","error":null}}}' ;;
  *) [ -n "$ID" ] && ok '{}' ;;
  esac
done
"#;

#[test]
fn a_codex_variant_runs_under_its_permission_mode_and_budget_on_estimated_cost() {
    let w = world();
    support::write_script(&w.home.join("bin/codex"), FAKE_CODEX);
    let variants = w.project.join("evals/variants");
    let off = std::fs::read_to_string(variants.join("rule-off.toml")).unwrap();
    let path = off.lines().find(|l| l.starts_with("PATH = ")).unwrap();
    for (name, model) in [("luna", "gpt-6-luna"), ("odd", "gpt-of-tomorrow")] {
        std::fs::write(
            variants.join(format!("{name}.toml")),
            format!(
                "agent = \"codex\"\nmodel = \"{model}\"\npermission_mode = \"default\"\n\
                 [env]\n{path}\n"
            ),
        )
        .unwrap();
    }
    let replay = |variant: &str| {
        let args = ["eval", "replay", "core", "--variant", variant, "-k", "1"];
        let more = ["--budget", "20", "--worker-timeout", "120s"];
        fw_with_agent(&w, &[&args[..], &more[..]].concat())
    };
    let refused = replay("odd");
    let why = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(!refused.status.success(), "{why}");
    assert!(
        why.contains("gpt-of-tomorrow, which has no known price"),
        "{why}"
    );
    assert!(!w.home.join("codex-received.jsonl").exists());

    let done = ok(&replay("luna"));
    assert!(done.contains("estimates from list prices"), "{done}");
    let run_id = done
        .lines()
        .find_map(|l| l.strip_prefix("run ")?.split(':').next())
        .unwrap()
        .to_owned();
    let sent = std::fs::read_to_string(w.home.join("codex-received.jsonl")).unwrap();
    let turn = sent.lines().find(|l| l.contains("turn/start")).unwrap();
    let turn: serde_json::Value = serde_json::from_str(turn).unwrap();
    assert_eq!(turn["params"]["permissions"], "flywheel-worker", "{turn}");
    assert_eq!(turn["params"]["approvalPolicy"], "on-request", "{turn}");
    assert!(turn["params"].get("sandboxPolicy").is_none(), "{turn}");

    let runs = ok(&fw_with_agent(&w, &["eval", "runs", "--json"]));
    let runs: serde_json::Value = serde_json::from_str(&runs).unwrap();
    let run = &runs["runs"][0];
    assert_eq!(run["cost_estimated"], true, "{run}");
    assert!(run["spent_usd"].as_f64().unwrap() > 0.0, "{run}");
    let report = ok(&fw_with_agent(&w, &["eval", "report", &run_id]));
    assert!(report.contains("~$"), "{report}");

    let read = ok(&fw_with_agent(
        &w,
        &[
            "eval",
            "review",
            &run_id,
            "--agent",
            "codex",
            "--no-coordinator",
        ],
    ));
    assert!(
        read.contains("with gpt-6-luna") && read.contains("clean"),
        "{read}"
    );
    let refused = fw_with_agent(&w, &["eval", "review", &run_id, "--agent", "gemini"]);
    let why = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(
        !refused.status.success() && why.contains("agy has no read-only mode"),
        "{why}"
    );
}
