#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

const VERBS: [&str; 37] = [
    "init",
    "worker",
    "autopilot",
    "autopilot-supervised",
    "triage",
    "status",
    "live",
    "history",
    "show",
    "say",
    "interrupt",
    "approve",
    "reject",
    "archive",
    "recover",
    "resolve",
    "pauses",
    "reland",
    "land",
    "recheck-blocked",
    "validate",
    "audit",
    "purge",
    "docs",
    "hub",
    "exec",
    "project",
    "spec",
    "config",
    "trust",
    "db",
    "eval",
    "harness",
    "self-update",
    "workflow",
    "next",
    "orchestrate",
];

const CLAP_VERBS: [&str; 4] = ["hub", "exec", "eval", "harness"];

struct Dump<'a> {
    bin: &'a str,
    root: &'a Path,
    cwd: &'a Path,
    entries: BTreeMap<String, String>,
}

impl Dump<'_> {
    fn run(&mut self, args: &[&str]) -> String {
        let mut command = Command::new(self.bin);
        command
            .args(args)
            .current_dir(self.cwd)
            .env("HOME", self.root)
            .env("FLYWHEEL_HOME", self.root.join("flywheel-home"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("CLAUDE_CONFIG_DIR", self.root.join("claude-config"))
            .env("NO_COLOR", "1")
            .env_remove("FLYWHEEL_PG_DSN")
            .env_remove("DATABASE_URL")
            .env_remove("COLUMNS")
            .stdin(Stdio::null());
        let output = command.output().expect("run fw");
        let code = match output.status.code() {
            Some(code) => code.to_string(),
            None => format!("signal {:?}", output.status),
        };
        let stdout = self.normalize(&String::from_utf8_lossy(&output.stdout));
        let stderr = self.normalize(&String::from_utf8_lossy(&output.stderr));
        let body = format!("exit: {code}\n--- stdout ---\n{stdout}--- stderr ---\n{stderr}");
        self.entries.insert(args.join("__"), body);
        stdout
    }

    fn normalize(&self, text: &str) -> String {
        text.replace(self.bin, "<BIN>")
            .replace(&self.root.display().to_string(), "<TMP>")
    }

    fn both(&mut self, args: &[&str]) -> String {
        let mut short: Vec<&str> = args.to_vec();
        short.push("-h");
        self.run(&short);
        let mut long: Vec<&str> = args.to_vec();
        long.push("--help");
        self.run(&long)
    }

    fn walk(&mut self, prefix: &[&str]) {
        let help = self.both(prefix);
        for name in subcommands(&help) {
            let mut next: Vec<&str> = prefix.to_vec();
            next.push(&name);
            self.walk(&next);
        }
    }
}

fn subcommands(help: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_section = false;
    for line in help.lines() {
        if line.trim_end() == "Commands:" {
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some(name) = line.split_whitespace().next()
            && name != "help"
            && line.starts_with("  ")
            && !line.starts_with("   ")
        {
            names.push(name.to_string());
        }
    }
    names
}

#[test]
fn dump_every_verb_help() {
    let bin = env!("CARGO_BIN_EXE_fw");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let cwd = root.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut dump = Dump {
        bin,
        root: &root,
        cwd: &cwd,
        entries: BTreeMap::new(),
    };

    dump.both(&[]);
    dump.both(&["--json"]);
    for verb in VERBS {
        if CLAP_VERBS.contains(&verb) {
            dump.walk(&[verb]);
        } else {
            dump.both(&[verb]);
        }
    }

    for verb in VERBS {
        for flag in ["-h", "--help"] {
            assert!(
                dump.entries.contains_key(&format!("{verb}__{flag}")),
                "no entry for {verb} {flag}"
            );
        }
    }
    for verb in ["hub", "eval", "harness"] {
        let prefix = format!("{verb}__");
        assert!(
            dump.entries
                .keys()
                .any(|k| k.starts_with(&prefix) && k.matches("__").count() >= 2),
            "no nested subcommand dumped under {verb}"
        );
    }
    assert!(
        !dump.entries.keys().any(|k| k.starts_with("steer")),
        "steer must not be dumped"
    );

    let out = match std::env::var_os("FLYWHEEL_HELP_DUMP_DIR") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => root.join("dump"),
    };
    std::fs::create_dir_all(&out).unwrap();
    for (name, body) in &dump.entries {
        let file = format!("fw__{name}.txt");
        std::fs::write(out.join(file), body).unwrap();
    }
}
