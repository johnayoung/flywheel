use super::*;

fn fixture(name: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("detect/fixtures")
        .join(format!("{name}.txt"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .map(str::to_owned)
        .collect()
}

fn read(kind: SessionKind, name: &str) -> Verdict {
    Manifest::bundled(kind).evaluate(&fixture(name))
}

#[track_caller]
fn assert_reads(kind: SessionKind, name: &str, state: Option<ScreenState>, rule: Option<&str>) {
    let verdict = read(kind, name);
    assert_eq!(
        (verdict.state, verdict.rule.as_deref()),
        (state, rule),
        "{name}: {verdict:#?}"
    );
}

use ScreenState::{Blocked, Hold, Idle, Working};

#[test]
fn bundled_manifests_parse_and_name_their_files() {
    for &kind in SessionKind::all() {
        let manifest = Manifest::bundled(kind);
        assert_eq!(manifest.kind, kind);
        assert_eq!(manifest.origin, Origin::Bundled);
        assert!(manifest.rule_ids().count() > 1);
        assert_eq!(manifest.file(), format!("{}.toml", kind.as_str()));
    }
}

#[test]
fn claude_rules_read_real_claude_code_screens() {
    let claude = SessionKind::Claude;
    assert_reads(claude, "claude-trust", Some(Blocked), Some("folder_trust"));
    assert_reads(
        claude,
        "claude-trust-narrow",
        Some(Blocked),
        Some("folder_trust"),
    );
    assert_reads(
        claude,
        "claude-permission-bash",
        Some(Blocked),
        Some("permission_prompt"),
    );
    assert_reads(
        claude,
        "claude-permission-write",
        Some(Blocked),
        Some("permission_prompt"),
    );
    assert_reads(
        claude,
        "claude-ask-question",
        Some(Blocked),
        Some("question"),
    );
    assert_reads(
        claude,
        "claude-ask-question-narrow",
        Some(Blocked),
        Some("question"),
    );
    assert_reads(claude, "claude-working", Some(Working), Some("turn_footer"));
    assert_reads(
        claude,
        "claude-approved",
        Some(Working),
        Some("turn_footer"),
    );
    assert_reads(claude, "claude-idle", Some(Idle), Some("prompt"));
    assert_reads(claude, "claude-idle-manual", Some(Idle), Some("prompt"));
    assert_reads(claude, "claude-interrupted", Some(Idle), Some("prompt"));
    assert_reads(claude, "claude-done", Some(Idle), Some("prompt"));
    assert_reads(
        claude,
        "claude-question-cancelled",
        Some(Idle),
        Some("prompt"),
    );
    assert_reads(
        claude,
        "claude-transcript-view",
        Some(Hold),
        Some("transcript_viewer"),
    );
}

#[test]
fn claude_details_and_evidence_come_from_the_screen() {
    let verdict = read(SessionKind::Claude, "claude-permission-write");
    assert_eq!(
        verdict.detail.as_deref(),
        Some("Do you want to create notes.txt?")
    );
    let rows: Vec<usize> = verdict.evidence.iter().map(|e| e.row).collect();
    assert!(rows.windows(2).all(|w| w[0] <= w[1]), "{rows:?}");
    assert!(
        verdict
            .evidence
            .iter()
            .any(|e| e.text.trim() == "Esc to cancel · Tab to amend"),
        "{verdict:#?}"
    );
    let trust = read(SessionKind::Claude, "claude-trust");
    assert_eq!(
        trust.detail.as_deref(),
        Some("asks whether to trust this folder")
    );
    assert_eq!(
        read(SessionKind::Claude, "claude-ask-question")
            .detail
            .as_deref(),
        Some("asks a question")
    );
}

#[test]
fn claude_turn_spinner_reads_working_without_the_footer() {
    let mut rows = fixture("claude-working");
    for row in &mut rows {
        if row.contains("esc to interrupt") {
            *row = "  ⏸ manual mode on".into();
        }
    }
    assert_eq!(
        Manifest::bundled(SessionKind::Claude)
            .evaluate(&rows)
            .rule
            .as_deref(),
        Some("turn_spinner")
    );
}

#[test]
fn codex_rules_read_codex_tui_screens() {
    let codex = SessionKind::Codex;
    assert_reads(codex, "codex-trust", Some(Blocked), Some("folder_trust"));
    assert_reads(
        codex,
        "codex-approval-exec",
        Some(Blocked),
        Some("approval"),
    );
    assert_reads(
        codex,
        "codex-approval-patch",
        Some(Blocked),
        Some("approval"),
    );
    assert_reads(
        codex,
        "codex-approval-network",
        Some(Blocked),
        Some("approval"),
    );
    assert_reads(
        codex,
        "codex-legacy-allow",
        Some(Blocked),
        Some("legacy_approval"),
    );
    for (name, rule) in [
        ("codex-trust-current", "folder_trust"),
        ("codex-hooks-review", "hooks_review"),
        ("codex-mcp-approval", "mcp_form"),
        ("codex-approval-edit", "approval"),
    ] {
        assert_reads(codex, name, Some(Blocked), Some(rule));
    }
    assert_reads(codex, "codex-starting", Some(Hold), Some("starting"));
    assert_ne!(
        read(codex, "codex-started").rule.as_deref(),
        Some("starting")
    );
    assert_reads(codex, "codex-question", Some(Blocked), Some("question"));
    assert_reads(codex, "codex-working", Some(Working), Some("turn_status"));
    assert_reads(codex, "codex-idle", Some(Idle), Some("composer"));
    assert_reads(codex, "codex-interrupted", Some(Idle), Some("composer"));
    for name in [
        "codex-approval-cross-thread",
        "codex-approval-mcp",
        "codex-approval-long-patch",
        "codex-approval-long-command",
    ] {
        assert_reads(codex, name, Some(Blocked), Some("approval"));
    }
    assert_reads(codex, "codex-mcp-form", Some(Blocked), Some("mcp_form"));
    let detail = |name| read(codex, name).detail;
    assert_eq!(
        detail("codex-approval-exec").as_deref(),
        Some("Would you like to run the following command? $ cargo test -p parser")
    );
    assert_eq!(
        detail("codex-approval-cross-thread").as_deref(),
        Some("Would you like to run the following command? $ echo hi")
    );
    assert_eq!(
        detail("codex-approval-patch").as_deref(),
        Some(
            "Would you like to make the following edits? Destination: /home/me/code/app/src/parser.rs"
        )
    );
    assert_eq!(
        detail("codex-approval-long-patch").as_deref(),
        Some("Would you like to make the following edits? src/lib.rs (+30 -0)")
    );
    assert_eq!(
        detail("codex-approval-mcp").as_deref(),
        Some("github needs your approval.")
    );
    assert_eq!(
        detail("codex-mcp-form").as_deref(),
        Some("Allow this request?")
    );
    assert_eq!(
        read(codex, "codex-approval-network").detail.as_deref(),
        Some("Do you want to approve network access to \"example.com\"?")
    );
}

#[test]
fn blocked_is_strict_quoted_prompts_and_unknown_screens_never_block() {
    assert_reads(
        SessionKind::Codex,
        "codex-quoted-approval",
        Some(Idle),
        Some("composer"),
    );
    let codex = Manifest::bundled(SessionKind::Codex);
    let footer_only = vec!["  Press enter to confirm or esc to cancel".to_owned()];
    assert_eq!(codex.evaluate(&footer_only).state, None);
    let mut exec = fixture("codex-approval-exec");
    exec.retain(|row| !row.contains("Press enter"));
    assert_ne!(codex.evaluate(&exec).state, Some(Blocked));
    let mut scrolled = fixture("codex-approval-exec");
    scrolled.extend(fixture("codex-idle"));
    assert_eq!(codex.evaluate(&scrolled).state, Some(Idle));
    for &kind in SessionKind::all() {
        let manifest = Manifest::bundled(kind);
        assert_eq!(manifest.evaluate(&[]).state, None);
        let noise: Vec<String> = (0..40).map(|i| format!("compiling crate {i}")).collect();
        assert_eq!(manifest.evaluate(&noise), Verdict::default());
    }
    let mut claude = fixture("claude-idle-manual");
    claude[6] = "❯ why does it ask Do you want to proceed? and 1. Yes".into();
    assert_eq!(
        Manifest::bundled(SessionKind::Claude)
            .evaluate(&claude)
            .state,
        Some(Idle)
    );
}

#[test]
fn shell_rules_see_password_and_confirm_prompts_on_the_last_line() {
    let shell = Manifest::bundled(SessionKind::Shell);
    let read = |lines: &[&str]| {
        let rows: Vec<String> = lines.iter().map(|l| (*l).to_owned()).collect();
        let v = shell.evaluate(&rows);
        (v.state, v.rule)
    };
    assert_eq!(
        read(&["$ sudo true", "[sudo] password for me:"]),
        (Some(Blocked), Some("password".into()))
    );
    assert_eq!(
        read(&["Enter passphrase for key '/home/me/.ssh/id_ed25519':"]),
        (Some(Blocked), Some("password".into()))
    );
    assert_eq!(
        read(&["Do you want to continue? [Y/n]"]),
        (Some(Blocked), Some("confirm".into()))
    );
    assert_eq!(
        read(&["Are you sure you want to continue connecting (yes/no/[fingerprint])?"]),
        (Some(Blocked), Some("confirm".into()))
    );
    assert_eq!(
        read(&["me@box:~/code$"]),
        (Some(Idle), Some("prompt".into()))
    );
    assert_eq!(
        read(&["[sudo] password for me:", "me@box:~$"]),
        (Some(Idle), Some("prompt".into()))
    );
    assert_eq!(read(&["building..."]), (None, None));
}

#[test]
fn traces_say_why_each_rule_did_not_match() {
    let manifest = Manifest::bundled(SessionKind::Codex);
    let (verdict, rules) = manifest.trace(&fixture("codex-working"));
    assert_eq!(verdict.rule.as_deref(), Some("turn_status"));
    let ids: Vec<&str> = manifest.rule_ids().collect();
    assert_eq!(rules.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ids);
    let at = ids.iter().position(|id| *id == "turn_status").unwrap();
    assert!(rules[at].matched && rules[at].reason.is_none());
    for rule in &rules[..at] {
        assert!(!rule.matched);
        assert!(rule.reason.as_deref().is_some_and(|r| !r.is_empty()));
    }
    for rule in &rules[at + 1..] {
        assert_eq!(
            rule.reason.as_deref(),
            Some("not tried: an earlier rule matched")
        );
    }
    let approval = rules.iter().find(|r| r.id == "approval").unwrap();
    assert!(
        approval
            .reason
            .as_deref()
            .unwrap()
            .starts_with("condition 1: no line matches"),
        "{approval:?}"
    );
}

fn parse(text: &str) -> Result<Manifest, ManifestError> {
    Manifest::parse(text, SessionKind::Codex, Origin::Bundled)
}

#[test]
fn manifests_are_validated() {
    let ok =
        "kind = \"codex\"\nversion = 2\n[[rule]]\nid = \"a\"\nstate = \"idle\"\nany = [\"x\"]\n";
    assert_eq!(parse(ok).unwrap().version, 2);
    let bad = |text: &str, needle: &str| {
        let e = parse(text).unwrap_err().0;
        assert!(e.contains(needle), "{e:?} lacks {needle:?}");
    };
    bad(
        "kind = \"claude\"\nversion = 1\n",
        "this file is for \"codex\"",
    );
    bad("kind = \"codex\"\nversion = 1\n", "no [[rule]]s");
    bad(&ok.replace("idle", "busy"), "state must be");
    bad(&ok.replace("id = \"a\"", "id = \"A b\""), "id must be");
    bad(
        &format!("{ok}[[rule]]\nid = \"a\"\nstate = \"idle\"\nany = [\"y\"]\n"),
        "duplicate id",
    );
    bad(&ok.replace("any = [\"x\"]", "lines = 3"), "no conditions");
    bad(
        &ok.replace("any = [\"x\"]", "any = [\"x\"]\nlines = 0"),
        "lines must be",
    );
    bad(
        &ok.replace("any = [\"x\"]", "any = [\"x\"]\nlines = 101"),
        "lines must be",
    );
    bad(&ok.replace("any = [\"x\"]", "line = ['(']"), "bad regex");
    bad(
        &ok.replace("any = [\"x\"]", "any = [\"  \"]"),
        "empty string",
    );
    bad(
        &ok.replace("any = [\"x\"]", "any = [\"x\"]\ndetail = \"d\""),
        "for blocked rules",
    );
    bad(
        &ok.replace("any = [\"x\"]", "anyy = [\"x\"]"),
        "unknown field",
    );
    bad(
        &ok.replace("any = [\"x\"]", "any = [\"x\"]\n[[rule.when]]\nlines = 2"),
        "when 1: no conditions",
    );
    let many: String = (0..=MAX_PATTERNS).map(|i| format!("\"p{i}\",")).collect();
    bad(
        &ok.replace("[\"x\"]", &format!("[{many}]")),
        "more than 16 patterns",
    );
    let long = "x".repeat(MAX_PATTERN_CHARS + 1);
    bad(
        &ok.replace("any = [\"x\"]", &format!("line = ['{long}']")),
        "longer than",
    );
    bad(
        &ok.replace("any = [\"x\"]", "line = ['\\w{200}\\w{200}']"),
        "bad regex",
    );
    let rules: String = (0..=MAX_RULES)
        .map(|i| format!("[[rule]]\nid = \"r{i}\"\nstate = \"idle\"\nany = [\"x\"]\n"))
        .collect();
    bad(
        &format!("kind = \"codex\"\nversion = 1\n{rules}"),
        "more than 64 rules",
    );
}

#[test]
fn rows_are_cut_and_only_the_live_bottom_is_read() {
    let manifest = parse(
        "kind = \"codex\"\nversion = 1\n[[rule]]\nid = \"far\"\nstate = \"blocked\"\nlines = 2\nany = [\"needle\"]\n[[rule]]\nid = \"tail\"\nstate = \"idle\"\nlines = 1\nline = ['x{3}$']\n",
    )
    .unwrap();
    let rows: Vec<String> = ["needle", "", "", "a", "", "b"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(manifest.evaluate(&rows).state, None);
    let rows: Vec<String> = ["a", "needle", "", "", "b", ""]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let verdict = manifest.evaluate(&rows);
    assert_eq!(verdict.rule.as_deref(), Some("far"));
    assert_eq!(verdict.evidence[0].row, 2);
    let wide = format!("{}xxx", "y".repeat(MAX_LINE_CHARS));
    assert_eq!(manifest.evaluate(&[wide]).state, None);
    let fits = format!("{}xxx", "y".repeat(MAX_LINE_CHARS - 3));
    assert_eq!(manifest.evaluate(&[fits]).state, Some(Idle));
}

fn write(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), text).unwrap();
}

fn expire(detection: &Detection) {
    detection.loaded.lock().unwrap().checked.take();
}

#[test]
fn overrides_win_bad_ones_are_reported_and_changes_reload() {
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().join(OVERRIDE_DIR);
    let detection = Detection::with_overrides_quiet(state.path());
    assert_eq!(
        detection.manifest(SessionKind::Codex).origin,
        Origin::Bundled
    );
    assert!(detection.problems().is_empty());

    let custom = "kind = \"codex\"\nversion = 7\n[[rule]]\nid = \"mine\"\nstate = \"blocked\"\ndetail = \"custom\"\nany = [\"approve me\"]\n";
    write(&dir, "codex.toml", custom);
    write(&dir, "cursor.toml", "kind = \"cursor\"\n");
    assert_eq!(detection.manifest(SessionKind::Codex).version, 1);
    expire(&detection);
    let codex = detection.manifest(SessionKind::Codex);
    assert_eq!(codex.version, 7);
    assert_eq!(
        codex.origin,
        Origin::Override {
            path: dir.join("codex.toml")
        }
    );
    let rows = vec!["please approve me".to_owned()];
    assert_eq!(codex.evaluate(&rows).rule.as_deref(), Some("mine"));
    assert_eq!(
        detection.manifest(SessionKind::Claude).origin,
        Origin::Bundled
    );
    let problems = detection.problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].path, dir.join("cursor.toml"));
    assert!(problems[0].error.contains("no such kind"));

    write(&dir, "codex.toml", &custom.replace("blocked", "stuck!"));
    expire(&detection);
    assert_eq!(
        detection.manifest(SessionKind::Codex).origin,
        Origin::Bundled
    );
    let problems = detection.problems();
    let codex_problem = problems
        .iter()
        .find(|p| p.path == dir.join("codex.toml"))
        .unwrap();
    assert!(
        codex_problem.error.contains("state must be")
            && codex_problem
                .error
                .contains("the bundled codex.toml is used"),
        "{codex_problem:?}"
    );
    write(
        &dir,
        "codex.toml",
        &custom.replace("version = 7", "version = 8"),
    );
    expire(&detection);
    assert_eq!(detection.manifest(SessionKind::Codex).version, 8);
    std::fs::remove_file(dir.join("codex.toml")).unwrap();
    expire(&detection);
    assert_eq!(
        detection.manifest(SessionKind::Codex).origin,
        Origin::Bundled
    );

    let huge = format!("{custom}# {}\n", "x".repeat(MAX_MANIFEST_BYTES as usize));
    write(&dir, "shell.toml", &huge.replace("codex", "shell"));
    expire(&detection);
    assert!(
        detection
            .problems()
            .iter()
            .any(|p| p.path == dir.join("shell.toml") && p.error.contains("larger than"))
    );
    assert_eq!(
        detection.manifest(SessionKind::Shell).origin,
        Origin::Bundled
    );
}

#[test]
fn explanations_carry_the_rule_evidence_trace_and_note() {
    let detection = Detection::bundled();
    let rows = fixture("codex-approval-exec");
    let e = explain::explain_screen(&detection, SessionKind::Codex, Some(&rows));
    let screen = e.screen.as_ref().unwrap();
    assert_eq!(screen.verdict.rule.as_deref(), Some("approval"));
    assert!(screen.fallback.is_none());
    assert!(!screen.verdict.evidence.is_empty());
    assert_eq!(e.manifest.file, "codex.toml");
    assert!(e.note.starts_with("idle is not authorization"));
    let json = serde_json::to_value(&e).unwrap();
    assert_eq!(json["manifest"]["origin"], "bundled");
    assert_eq!(json["screen"]["state"], "blocked");
    assert_eq!(json["screen"]["evidence"][0]["row"], 6);
    let mut out = Vec::new();
    explain::render(&json, &mut out);
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("screen   blocked by codex.toml#approval (bundled, version 1)"),
        "{text}"
    );
    assert!(text.contains("+ approval"), "{text}");
    assert!(
        text.contains("note     idle is not authorization"),
        "{text}"
    );
    let e = explain::explain_screen(&detection, SessionKind::Codex, Some(&["make".to_owned()]));
    assert!(
        e.screen
            .unwrap()
            .fallback
            .unwrap()
            .contains("never blocked")
    );
}

#[test]
fn fw_hub_explain_reads_a_saved_screen_against_local_overrides() {
    let state = tempfile::tempdir().unwrap();
    let screen = state.path().join("screen.txt");
    std::fs::write(&screen, fixture("codex-approval-patch").join("\n")).unwrap();
    let run = |extra: &[&str]| {
        let mut args: Vec<String> = ["explain", "--file"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        args.push(screen.display().to_string());
        args.extend(["--state-dir".to_owned(), state.path().display().to_string()]);
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::cli::run(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    };
    let (code, out, err) = run(&["--kind", "codex"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("screen   blocked by codex.toml#approval (bundled, version 1)  -- Would you like to make the following edits?"), "{out}");
    assert!(
        out.contains("Press enter to confirm or esc to cancel"),
        "{out}"
    );
    assert!(
        out.contains(
            "- folder_trust       blocked  condition 1: no line matches '(?i)^\\s*(?:enter continue\\b|press enter to continue\\b)' in the last 1 lines"
        ),
        "{out}"
    );
    write(
        &state.path().join(OVERRIDE_DIR),
        "codex.toml",
        "kind = \"codex\"\nversion = 3\n[[rule]]\nid = \"edits\"\nstate = \"working\"\nany = [\"make the following edits\"]\n",
    );
    write(
        &state.path().join(OVERRIDE_DIR),
        "claude.toml",
        "kind = \"claude\"\n",
    );
    let (code, out, _) = run(&["--agent", "codex", "--json"]);
    assert_eq!(code, 0);
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["screen"]["rule"], "edits");
    assert_eq!(json["manifest"]["origin"], "override");
    assert_eq!(json["manifest"]["version"], 3);
    let detection = Detection::with_overrides_quiet(state.path());
    assert_eq!(
        detection.manifest(SessionKind::Codex).source_file(),
        "agent-detection/codex.toml"
    );
    assert_eq!(
        Manifest::bundled(SessionKind::Codex).source_file(),
        "codex.toml"
    );
    assert!(
        json["problems"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("claude.toml")
    );
    let (code, _, err) = run(&[]);
    assert_eq!(code, 2, "{err}");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        crate::cli::run(&["explain".to_owned()], &mut out, &mut err),
        2
    );
}

#[test]
fn gemini_rules_read_captured_agy_screens() {
    for (name, state, rule) in [
        ("gemini-idle", Idle, "prompt"),
        ("gemini-interrupted", Idle, "prompt"),
        ("gemini-mode-hint", Idle, "prompt"),
        ("gemini-redraw", Hold, "redraw"),
        ("gemini-working", Working, "turn_spinner"),
        ("gemini-trust", Blocked, "folder_trust"),
        ("gemini-signed-out-44", Blocked, "sign_in"),
        ("gemini-signed-out-130", Blocked, "sign_in"),
        ("gemini-approval-command", Blocked, "permission_prompt"),
        ("gemini-approval-edit", Blocked, "permission_prompt"),
        ("gemini-approval-mcp", Blocked, "permission_prompt"),
        ("gemini-approval-subagent", Blocked, "subagent_permission"),
        ("gemini-question", Blocked, "question"),
        ("gemini-mcp-screen", Hold, "mcp_screen"),
    ] {
        assert_reads(SessionKind::Gemini, name, Some(state), Some(rule));
    }
}

#[test]
fn claude_2_1_354_dialogs_are_read_like_the_older_ones() {
    let claude = SessionKind::Claude;
    for (name, rule) in [
        ("claude-354-permission-bash", "permission_prompt"),
        ("claude-354-permission-write", "permission_prompt"),
        ("claude-354-permission-edit", "permission_prompt"),
        ("claude-354-permission-fetch", "permission_prompt"),
        ("claude-354-permission-read", "permission_prompt"),
        ("claude-354-question", "question"),
        ("claude-354-question-narrow", "question"),
        ("claude-354-question-multi", "question"),
        ("claude-354-question-submit", "question"),
        ("claude-354-plan", "plan_approval"),
        ("claude-354-plan-narrow", "plan_approval"),
        ("claude-354-trust", "folder_trust"),
        ("claude-354-trust-narrow", "folder_trust"),
        ("claude-354-trust-repository", "folder_trust"),
        ("claude-354-auto-mode-offer", "auto_mode_offer"),
    ] {
        assert_reads(claude, name, Some(Blocked), Some(rule));
    }
    assert_eq!(
        read(claude, "claude-354-trust-repository")
            .detail
            .as_deref(),
        Some("asks whether to trust this folder")
    );
    assert_eq!(
        read(claude, "claude-354-permission-edit").detail.as_deref(),
        Some("Do you want to make this edit to notes.txt?")
    );
    let mut closed = fixture("claude-354-permission-bash");
    closed.extend(fixture("claude-idle"));
    assert_ne!(
        Manifest::bundled(claude).evaluate(&closed).state,
        Some(Blocked)
    );
}

#[test]
fn claude_dialogs_wrapped_at_any_width_wait_on_the_operator() {
    let claude = SessionKind::Claude;
    for width in [44, 80, 130] {
        for (name, rule) in [
            ("claude-354-wrapped-bash", "permission_prompt"),
            ("claude-354-wrapped-token", "permission_prompt"),
            ("claude-354-wrapped-multiline", "permission_prompt"),
            ("claude-354-wrapped-withheld", "permission_prompt"),
            ("claude-354-wrapped-edit", "permission_prompt"),
            ("claude-354-wrapped-write", "permission_prompt"),
            ("claude-354-wrapped-read", "permission_prompt"),
            ("claude-354-wrapped-fetch", "permission_prompt"),
            ("claude-354-wrapped-subagent-bash", "permission_prompt"),
            ("claude-354-wrapped-subagent-write", "permission_prompt"),
            ("claude-357-wrapped-mcp", "permission_prompt"),
            ("claude-354-wrapped-question", "question"),
            ("claude-354-wrapped-questions", "question"),
            ("claude-306-wrapped-bash", "permission_prompt"),
            ("claude-306-wrapped-token", "permission_prompt"),
            ("claude-306-wrapped-edit", "permission_prompt"),
            ("claude-306-wrapped-read", "permission_prompt"),
            ("claude-354-settings-warning", "settings_warning"),
            ("claude-354-settings-error", "settings_warning"),
        ] {
            assert_reads(
                claude,
                &format!("{name}-{width}"),
                Some(Blocked),
                Some(rule),
            );
        }
    }
    for (width, rule) in [
        (44, "question_wrapped_footer"),
        (80, "question"),
        (130, "question"),
    ] {
        let name = format!("claude-306-wrapped-question-{width}");
        assert_reads(claude, &name, Some(Blocked), Some(rule));
    }
}

#[test]
fn codex_near_its_limit_waits_on_the_operator() {
    let codex = SessionKind::Codex;
    assert_reads(
        codex,
        "codex-rate-limit-switch",
        Some(Blocked),
        Some("rate_limit_switch"),
    );
    let mut older = fixture("codex-rate-limit-switch");
    for row in &mut older {
        if row.contains("enter select") {
            *row = "  Press enter to confirm or esc to go back".into();
        }
    }
    let manifest = Manifest::bundled(codex);
    assert_eq!(manifest.evaluate(&older).state, Some(Blocked));
    let mut answered = fixture("codex-rate-limit-switch");
    answered.extend(fixture("codex-idle"));
    assert_eq!(manifest.evaluate(&answered).state, Some(Idle));
}

#[test]
fn explain_says_failed_for_a_failed_turn_and_done_for_a_finished_one() {
    let said = |event: &str| {
        let view = serde_json::json!({
            "session": { "id": "s1", "name": "x" }, "kind": "codex",
            "status": { "status": "done", "since": "2026-12-23T03:23:48Z" },
            "source": { "kind": "hook", "agent": "codex", "event": event },
            "source_label": "hook",
        });
        let mut out = Vec::new();
        explain::render(&view, &mut out);
        String::from_utf8(out).unwrap()
    };
    assert!(said(explain::FAILED_TURN).contains("status   failed  since"));
    assert!(said("Stop").contains("status   done  since"));
}
