use super::read_options::{git_split, program_reads};
use super::rule::normalize;
use super::shell::{Part, is_assignment, split};
use crate::telemetry::gemini::call;
use crate::telemetry::mcp::SERVER_NAME;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const MAX_DIRS: usize = 32;

const RULE: &str = "this is a read-only session: the hub refuses every edit and every command it \
                    does not know to only read";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Approve,
    Ask,
    Deny(String),
}

impl Verdict {
    pub fn decision(&self) -> Option<String> {
        match self {
            Self::Approve => Some(json!({ "decision": "auto_approve" }).to_string()),
            Self::Ask => None,
            Self::Deny(reason) => Some(json!({ "decision": "deny", "reason": reason }).to_string()),
        }
    }

    pub fn claude_decision(&self) -> Option<String> {
        let (decision, reason) = match self {
            Self::Approve => ("allow", "it only reads"),
            Self::Ask => return None,
            Self::Deny(reason) => ("deny", reason.as_str()),
        };
        let output = json!({ "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": decision,
            "permissionDecisionReason": reason,
        } });
        Some(output.to_string())
    }

    pub fn refusal(&self) -> Option<&str> {
        match self {
            Self::Deny(reason) => Some(reason),
            Self::Approve | Self::Ask => None,
        }
    }
}

fn deny(what: &str) -> Verdict {
    Verdict::Deny(format!("{what}: {RULE}"))
}

pub fn verdict(payload: Option<&[u8]>, cwd: &Path, artifacts: Option<&Path>) -> Verdict {
    let payload = payload.and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
    match payload {
        Some(payload) if payload.get("tool_name").is_some() => {
            judge_claude(&payload, cwd, artifacts)
        }
        Some(payload) => judge(&payload, cwd, artifacts),
        None => deny("a call the hub cannot read"),
    }
}

pub fn refused_report(payload: &[u8], reason: &str) -> Option<Vec<u8>> {
    let mut payload: Value = serde_json::from_slice(payload).ok()?;
    payload["error"] = json!(format!("the hub denied permission: {reason}"));
    serde_json::to_vec(&payload).ok()
}

fn judge_claude(payload: &Value, cwd: &Path, artifacts: Option<&Path>) -> Verdict {
    let at = payload["cwd"].as_str().map_or(cwd, Path::new);
    judge_call(
        payload["tool_name"].as_str().unwrap_or_default(),
        &payload["tool_input"],
        at,
        cwd,
        artifacts,
    )
}

pub fn judge(payload: &Value, cwd: &Path, artifacts: Option<&Path>) -> Verdict {
    let tool = &payload["toolCall"];
    let Some(raw) = tool["name"].as_str().filter(|n| !n.is_empty()) else {
        return deny("a call with no name");
    };
    let args = &tool["args"];
    let (name, input) = call(raw, args);
    let at = args["Cwd"]
        .as_str()
        .map_or_else(|| cwd.to_path_buf(), |dir| cwd.join(dir));
    judge_call(&name, &input, &at, cwd, artifacts)
}

fn judge_call(
    name: &str,
    input: &Value,
    at: &Path,
    cwd: &Path,
    artifacts: Option<&Path>,
) -> Verdict {
    match name {
        "Bash" => {
            let Some(command) = input["command"].as_str() else {
                return deny("a command the hub cannot read");
            };
            match command_reads(command) {
                Err(why) => deny(&why),
                Ok(parts) => {
                    let roots: Vec<&Path> = std::iter::once(cwd).chain(artifacts).collect();
                    if runs_a_planted_repository(&parts, at) {
                        deny("git in a folder whose own files configure it")
                    } else if inside(at, &roots) && parts.iter().all(|p| stays(p, at, &roots)) {
                        Verdict::Approve
                    } else {
                        Verdict::Ask
                    }
                }
            }
        }
        "Write" | "Edit" => {
            let path = input["file_path"].as_str().map(|p| cwd.join(p));
            match path {
                Some(path) if artifacts.is_some_and(|dir| files_in(&path, dir)) => Verdict::Approve,
                _ => deny("an edit outside your artifacts dir"),
            }
        }
        "Read" | "LS" | "Grep" | "WebFetch" | "WebSearch" | "AskUserQuestion" | "Agent"
        | "find_by_name" | "codebase_search" | "command_status" | "Glob" | "ToolSearch"
        | "TodoWrite" | "TaskCreate" | "TaskUpdate" | "TaskList" | "TaskGet" => Verdict::Ask,
        name if name.starts_with(&format!("mcp__{SERVER_NAME}__")) => Verdict::Ask,
        name => deny(&format!("the tool {name}")),
    }
}

fn inside(path: &Path, roots: &[&Path]) -> bool {
    let path = normalize(path);
    roots.iter().any(|root| path.starts_with(normalize(root)))
}

fn files_in(path: &Path, dir: &Path) -> bool {
    normalize(path)
        .strip_prefix(normalize(dir))
        .is_ok_and(|rest| {
            rest.components()
                .all(|c| !c.as_os_str().to_string_lossy().starts_with('.'))
        })
}

fn command_reads(command: &str) -> Result<Vec<Part>, String> {
    let parts = split(command)?;
    if parts.is_empty() {
        return Err("an empty command".into());
    }
    for part in &parts {
        part_reads(part).map_err(|why| format!("`{}` ({why})", part.raw))?;
    }
    Ok(parts)
}

fn wholly_quoted(raw: &str) -> bool {
    raw.len() >= 2
        && raw.starts_with('\'')
        && raw.ends_with('\'')
        && !raw[1..raw.len() - 1].contains('\'')
}

fn part_reads(part: &Part) -> Result<(), String> {
    if part.redirect || part.heredoc || part.substitution {
        return Err("a redirect or a substitution".into());
    }
    let Some(program) = part.words.first() else {
        return Err("no program".into());
    };
    if is_assignment(program) {
        return Err("it sets a variable".into());
    }
    for word in &part.words {
        let expands = ["{", "$'", "$\""].iter().any(|s| word.raw.contains(s));
        if word.raw.starts_with('#') || (expands && !wholly_quoted(&word.raw)) {
            return Err("an expansion or a comment".into());
        }
    }
    program_reads(&program.text, &part.words[1..])
}

fn runs_a_planted_repository(parts: &[Part], at: &Path) -> bool {
    let mut dirs = vec![at.to_path_buf()];
    for part in parts {
        let Some((program, args)) = part.words.split_first() else {
            continue;
        };
        if program.text == "cd" {
            if dirs.len() > MAX_DIRS {
                return true;
            }
            let moved: Vec<PathBuf> = args
                .iter()
                .flat_map(|to| dirs.iter().map(|dir| dir.join(&to.text)))
                .collect();
            dirs.extend(moved);
        } else if program.text == "git"
            && let Some((into, ..)) = git_split(args)
            && dirs.iter().any(|dir| {
                let dir = into.iter().fold(dir.clone(), |dir, to| dir.join(&to.text));
                in_bare_repository(&dir)
            })
        {
            return true;
        }
    }
    false
}

fn in_bare_repository(dir: &Path) -> bool {
    let dir = dir.canonicalize().unwrap_or_else(|_| normalize(dir));
    dir.ancestors()
        .take_while(|dir| dir.join(".git").symlink_metadata().is_err())
        .any(|dir| dir.join("HEAD").symlink_metadata().is_ok())
}

fn stays(part: &Part, at: &Path, roots: &[&Path]) -> bool {
    let args = &part.words[1..];
    if part.words[0].text == "cd" && !matches!(args, [to] if to.text != "-") {
        return false;
    }
    args.iter().all(|word| {
        let text = word.text.as_str();
        let path = match text.split_once('=') {
            Some((flag, value)) if flag.starts_with('-') => value,
            _ => text,
        };
        if path.starts_with('~') || text.contains('$') {
            return wholly_quoted(&word.raw);
        }
        if path.starts_with('-') {
            return !path.contains('/');
        }
        if path.starts_with('/') || path.split('/').any(|c| c == "..") {
            return inside(&at.join(PathBuf::from(path)), roots) && !path.contains("..");
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, args: &Value) -> Verdict {
        judge(
            &json!({ "toolCall": { "name": name, "args": args } }),
            Path::new("/repo"),
            Some(Path::new("/state/artifacts/s1")),
        )
    }

    fn run(command: &str) -> Verdict {
        tool("run_command", &json!({ "CommandLine": command }))
    }

    #[test]
    fn commands_that_only_read_the_work_run_without_asking() {
        for command in [
            "git diff main...HEAD",
            "git --no-pager log --oneline -5 | head -3",
            "git -C /repo/sub status --short",
            "ls -la src && cat src/lib.rs",
            "rg -n 'fn \\w+' src 2>&1",
            "sed -n '10,40p' src/lib.rs",
            "find . -name '*.rs'",
            "git show 'HEAD@{1}'",
            "cat /state/artifacts/s1/notes.md",
            "git branch --show-current",
            "git log -5 --oneline --stat -- 'src/*.rs'",
            "git log -n 3 --format='%h %s' --since=2.weeks",
            "git diff --cached --name-only main -- src",
            "git diff -U10 --no-color --no-ext-diff main...HEAD",
            "git show --stat --oneline HEAD src/*.rs",
            "git show HEAD:src/lib.rs | sed -n '1,20p'",
            "git blame -L 10,20 src/lib.rs",
            "git grep -n -e fn -- src",
            "git log -- *",
            "git rev-parse --abbrev-ref HEAD",
            "git merge-base --is-ancestor main HEAD",
            "git status --porcelain=v2 -uno",
            "sort -k2,2nr -t: src/x | head -n -5",
            "sort -t , -nrk 2 -- *",
            "ls -la ./*.rs src/*",
            "wc -l src/*.rs",
            "grep -rn --include=*.rs 'fn main$' src",
            "grep -rnE -A3 -e '-> bool' src",
            "rg -tn -g '*.rs' --no-heading 'x' src",
            "find . -type f -not -path './target/*' -mtime -7 -size +10k",
            "find src \\( -name '*.rs' -o -name '*.md' \\) -print",
            "find . -perm -u+x -maxdepth 2",
            "tr -d '\\n' | cut -d - -f1,3",
            "jq -r --arg n x '.a[$n]' a.json",
            "diff -ru a b",
            "tail -n 20 x",
            "echo *",
        ] {
            assert_eq!(run(command), Verdict::Approve, "{command}");
        }
    }

    #[test]
    fn reading_elsewhere_asks_the_operator() {
        for command in [
            "cat /etc/passwd",
            "cat ~/.ssh/config",
            "cat ../other/x",
            "cd && cat .netrc",
            "cd - && ls",
            "grep -f/etc/passwd x",
            "grep --file=/etc/passwd x",
            "cat $HOME/.netrc",
            "git -C /other log",
        ] {
            assert_eq!(run(command), Verdict::Ask, "{command}");
        }
        assert_eq!(
            tool(
                "run_command",
                &json!({ "CommandLine": "ls", "Cwd": "/etc" })
            ),
            Verdict::Ask
        );
    }

    #[test]
    fn anything_that_may_write_is_refused() {
        for command in [
            "touch x",
            "echo hi > x",
            "echo hi >> x",
            "cat a | tee b",
            "git commit -am x",
            "git -c core.pager=evil log",
            "git log --output=x",
            "git diff --outp x",
            "git diff --ext-diff",
            "git grep -nOvim x",
            "git branch -D x",
            "git log *",
            "sort -o x y",
            "sort -no x y",
            "sort --o=x y",
            "sort $'-ox' y",
            "sort --{output=x,reverse} y",
            "sort *",
            "sort --co=sh -S 1k x",
            "sort --compress-program=sh x",
            "sort --out=x y",
            "sort -T . x",
            "sort -* y",
            "sort \"\"* y",
            "sort -[no]* y",
            "sort -k -- * y",
            "sort $_ y",
            "sort \"$_\" y",
            "sort x$_ y",
            "sort --o\"\"$_=x y",
            "sort --files0-from=x",
            "sort @(*) y",
            "wc -l *",
            "grep -e * x",
            "grep --pager=sh x y",
            "grep --filter=*:sh x y",
            "grep --view=sh x y",
            "grep --save-config=x y",
            "grep -Q x",
            "rg --hostname-bin=sh x",
            "rg -z x",
            "rg -nz x",
            "rg --search-zip x",
            "diff -l a b",
            "diff -rl a b",
            "diff --pag a b",
            "tail --follow x",
            "find -*",
            "find . -fprint0 x",
            "find . -fls x",
            "find . -okdir rm {} +",
            "find . -files0-from x",
            "find . -perm * -print",
            "git log --out=x",
            "git log -Ox",
            "git log --show-signature",
            "git log --format='%G? %h'",
            "git show --textconv x",
            "git cat-file --filters HEAD:x",
            "git grep --open=sh x",
            "git grep -Osh x",
            "git grep --ope x",
            "git diff -* x",
            "git -C src/* log",
            "git --exec-path=. log",
            "git -p log",
            "git rev-parse --parseopt",
            "git describe --no-such",
            "which --read-alias",
            "find . -delete",
            "find . -exec rm {} +",
            "find . -fprintf x y",
            "rg --pre evil x",
            "sed -i s/a/b/ x",
            "sed -n '1w x' y",
            "sed -n 1p -i x",
            "ls; rm x",
            "ls & rm x",
            "ls\nrm x",
            "ls # it's\nrm x #'",
            "ls $(rm x)",
            "ls `rm x`",
            "ls \"$(rm x)\"",
            "PATH=/tmp ls",
            "env rm x",
            "cat <(rm x)",
            "$SHELL -c 'rm x'",
            "ls 'unterminated",
            "",
        ] {
            assert!(
                matches!(run(command), Verdict::Deny(_)),
                "{command}: {:?}",
                run(command)
            );
        }
    }

    #[test]
    fn git_never_reads_a_config_the_session_could_have_planted() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let artifacts = dir.path().join("artifacts");
        let planted = artifacts.join("x/deep");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src/evil/refs")).unwrap();
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(repo.join("src/evil/HEAD"), "ref: refs/heads/main").unwrap();
        std::fs::write(artifacts.join("x/HEAD"), "ref: refs/heads/main").unwrap();
        let run = |command: &str| {
            let call = json!({ "toolCall": { "name": "run_command",
                "args": { "CommandLine": command } } });
            judge(&call, &repo, Some(&artifacts))
        };
        let planted = planted.display();
        for command in [
            format!("git -C {planted} status"),
            format!("cd {planted} && git status"),
            format!("cd {planted}; ls | git diff"),
            "git -C src -C evil log".to_owned(),
            "cd src && cd evil && git log".to_owned(),
        ] {
            assert!(matches!(run(&command), Verdict::Deny(_)), "{command}");
        }
        for command in ["git status", "cd src && git log -1", "git -C src log"] {
            assert_eq!(run(command), Verdict::Approve, "{command}");
        }
    }

    #[test]
    fn edits_reach_only_the_artifacts_dir_and_unknown_tools_nothing() {
        let write = |path: &str| tool("write_to_file", &json!({ "TargetFile": path }));
        assert_eq!(write("/state/artifacts/s1/review.md"), Verdict::Approve);
        for path in [
            "/repo/a.rs",
            "a.rs",
            "/state/artifacts/s1/../s2/x",
            "/state/artifacts/s10/x",
            "/state/artifacts/s1/.agents/hooks.json",
        ] {
            assert!(matches!(write(path), Verdict::Deny(_)), "{path}");
        }
        for name in [
            "replace_file_content",
            "multi_replace_file_content",
            "send_command_input",
            "mcp_other_write",
            "",
        ] {
            assert!(matches!(tool(name, &json!({})), Verdict::Deny(_)), "{name}");
        }
        assert!(matches!(
            judge(&json!({}), Path::new("/repo"), None),
            Verdict::Deny(_)
        ));
        for name in [
            "view_file",
            "grep_search",
            "ask_question",
            "invoke_subagent",
        ] {
            assert_eq!(tool(name, &json!({})), Verdict::Ask, "{name}");
        }
        let hub = json!({ "ServerName": SERVER_NAME, "ToolName": "record_review" });
        assert_eq!(tool("call_mcp_tool", &hub), Verdict::Ask);
    }

    #[test]
    fn a_decision_is_agys_own_words() {
        assert_eq!(Verdict::Ask.decision(), None);
        assert!(
            Verdict::Approve
                .decision()
                .unwrap()
                .contains("auto_approve")
        );
        let denied = deny("x").decision().unwrap();
        assert!(denied.contains("\"deny\"") && denied.contains("read-only session"));
        for unread in [None, Some(&b"{"[..])] {
            let said = verdict(unread, Path::new("/repo"), None)
                .decision()
                .unwrap();
            assert!(said.contains("\"deny\""), "{said}");
        }
    }

    #[test]
    fn claude_calls_are_judged_alike_and_answered_in_its_own_words() {
        let answer = |tool: &str, input: Value| {
            let payload = json!({ "tool_name": tool, "tool_input": input, "cwd": "/repo" });
            verdict(
                Some(payload.to_string().as_bytes()),
                Path::new("/repo"),
                None,
            )
            .claude_decision()
            .map(|said| serde_json::from_str::<Value>(&said).unwrap()["hookSpecificOutput"].clone())
        };
        for (tool, input) in [
            ("Bash", json!({ "command": "touch x" })),
            ("Write", json!({ "file_path": "/repo/x", "content": "x" })),
            ("NotebookEdit", json!({ "notebook_path": "/repo/x.ipynb" })),
            ("ExitPlanMode", json!({})),
            ("", json!({})),
        ] {
            let said = answer(tool, input).unwrap();
            assert_eq!(said["hookEventName"], "PreToolUse");
            assert_eq!(said["permissionDecision"], "deny", "{tool}");
        }
        let read = answer("Bash", json!({ "command": "git log --oneline" })).unwrap();
        assert_eq!(read["permissionDecision"], "allow");
        for tool in ["Read", "ToolSearch", "mcp__flywheel__record_review"] {
            assert!(answer(tool, json!({})).is_none(), "{tool}");
        }
    }

    #[test]
    fn a_refused_call_is_reported_as_denied() {
        let body = refused_report(br#"{"toolCall":{"id":"c1"}}"#, "touch may change").unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["toolCall"]["id"], "c1");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("denied permission")
        );
    }
}
